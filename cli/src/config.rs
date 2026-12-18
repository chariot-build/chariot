use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use chariot_config::{
    DEFAULT_LUA_CONFIG_PATH, SourceOverride,
    lua::eval_lua_config,
    project::{ProjectConfig, read_project_config},
};
use chariot_core::{
    DEFAULT_TARGET_PREFIX, collect_all_hashes,
    config::{Config, GlobalEnvironment},
    workdir::{WorkDirectory, WorkDirectoryParent},
};
use chariot_util::fs::join_soft;
use dialoguer::Confirm;

use crate::{args::ConfigOptions, cache::Cache, cli_config::CliConfig};

pub struct ResolvedProfile {
    pub workdir_parent: Arc<WorkDirectoryParent>,
    pub local_sources_workdir: WorkDirectory,
    pub project_config: ProjectConfig,
    pub config: Config,
}

pub fn resolve_profile(cache: &Cache, config_opts: ConfigOptions, local_config: &CliConfig) -> Result<ResolvedProfile> {
    let options = HashMap::from_iter(config_opts.option);

    let workdir_parent = cache.open_workdir_parent()?;
    let local_sources_workdir = WorkDirectory::create(&workdir_parent)?;

    let (project_config, config_dir) = read_project_config_and_dir(&config_opts.project_config)?;

    let config = load_profile_config(
        &project_config,
        &config_dir,
        config_opts.arch.clone(),
        options.clone(),
        local_sources_workdir.path(),
        local_config.get_source_overrides(),
    )?;

    let hashes = collect_all_hashes(&config)
        .into_iter()
        .map(|(cat, hash)| (cat.to_string(), hash))
        .collect();
    let packages = config.packages.iter().map(|pkg| (pkg.platform, pkg.name.as_str())).collect();

    if !cache
        .1
        .cache_profile(false, true, &config_opts.arch, &options.iter().collect(), &hashes, &packages)?
    {
        let ok = config_opts.allow_new_profiles
            || Confirm::new()
                .default(true)
                .with_prompt("Detected a new profile (profile describes a specific combination of architecture and options). Proceed?")
                .interact()?;

        if !ok {
            bail!("Canceled by user");
        }

        cache
            .1
            .cache_profile(true, true, &config_opts.arch, &options.iter().collect(), &hashes, &packages)?;
    }

    Ok(ResolvedProfile {
        workdir_parent,
        local_sources_workdir,
        project_config,
        config,
    })
}

pub fn read_project_config_and_dir(project_config_path: &Path) -> Result<(ProjectConfig, PathBuf)> {
    let project_config_path = project_config_path
        .canonicalize()
        .context("Failed to canonicalize (find absolute path of) project config")?;

    let config_dir = project_config_path
        .parent()
        .context("Failed to resolve directory of project config")?
        .to_path_buf();

    let project_config = read_project_config(&project_config_path).context("Failed to read project config")?;

    Ok((project_config, config_dir))
}

pub fn load_profile_config(
    project_config: &ProjectConfig,
    config_dir: &Path,
    arch: String,
    options: HashMap<String, String>,
    local_sources_workdir: impl AsRef<Path>,
    source_overrides: Vec<SourceOverride>,
) -> Result<Config> {
    let target_prefix = project_config
        .global_environment
        .target_prefix
        .clone()
        .unwrap_or_else(|| String::from(DEFAULT_TARGET_PREFIX));

    let global_environment = Arc::new(GlobalEnvironment {
        global_environment_variables: project_config.global_environment.environment_variables.clone(),
        global_native_packages: project_config.global_environment.native_packages.clone(),
        rootfs_manifest_hash: project_config.rootfs.hash.clone(),
        target_prefix,
        target_arch: arch,
    });

    let lua_config_path = join_soft(
        config_dir,
        project_config.lua_path.clone().unwrap_or(PathBuf::from(DEFAULT_LUA_CONFIG_PATH)),
    );

    eval_lua_config(
        &lua_config_path,
        config_dir,
        global_environment,
        options,
        local_sources_workdir,
        source_overrides,
    )
    .context("Failed to evaluate lua config")
}
