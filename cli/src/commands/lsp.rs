use std::{
    collections::{BTreeSet, HashMap},
    env::current_dir,
    io::{stderr, stdout},
    iter,
    path::PathBuf,
};

use anyhow::{Context, Result, bail};
use chariot_core::{
    bash_command,
    buildcache::BuildDirectory,
    config::{package::PackagePlatform, source::SourceBase},
    execenv::{
        EXECENV_BUILD_DIRECTORY_PATH, EXECENV_SOURCE_DIRECTORY_PATH, EXECENV_SOURCES_DIRECTORY_PATH, EXECENV_SYSROOT_DIRECTORY_PATH, ExecEnv,
        ExecEnvInputs, ExecEnvSpec, build_dir_mount,
    },
    workdir::WorkDirectory,
};
use chariot_rootfs::StderrTarget;
use chariot_runtime::{Mount, MountKind, Overlay};

use crate::{
    args::{LspOptions, SupportedLsp},
    build::{find_package, prepare_build, run_build},
    cache::Cache,
    cli_config::CliConfig,
    reporter::{Activity, Reporter},
};

pub fn run(lsp_options: LspOptions, local_config: &CliConfig) -> Result<()> {
    let cache = Cache::get(&lsp_options.common_build_opts.config_opts.cache)?;
    let (reporter, _render_handle) = Reporter::new(lsp_options.common_build_opts.simple_output, cache.logs().start_run());

    let mode = lsp_options.execution_opts.failure_mode();
    let (ctx, config, _local_sources_workdir) = prepare_build(&cache, lsp_options.common_build_opts, local_config, &reporter)?;

    let build_env_pkg = find_package(&config, PackagePlatform::Target, &lsp_options.package)
        .with_context(|| format!("Failed to resolve package `{}`", lsp_options.package))?;

    let lsp_pkgs = BTreeSet::from(match lsp_options.lsp {
        SupportedLsp::Clangd => match ctx.rootfs.lookup_package_of_binary("clangd") {
            None => bail!("Manifest is missing a clangd binary to package mapping"),
            Some(package) => [package.clone()],
        },
    });

    let manager = run_build(&ctx, reporter.clone(), &[], &[build_env_pkg], mode)?;

    let mut spec = ExecEnvSpec::package(build_env_pkg, manager.package_inputs(build_env_pkg));
    spec.native_packages.push(&lsp_pkgs);

    let exec_env = reporter.activity(
        Activity {
            label: String::from("lsp environment"),
            log: None,
        },
        |id| ExecEnv::assemble(&ctx, &spec, None, None, &|hash| reporter.pkgset(id, hash), |key| reporter.depset(id, key)),
    )?;

    let build_dir = BuildDirectory::get_ro(&ctx.build_cache, build_env_pkg.platform, build_env_pkg.get_arch(), &build_env_pkg.name)
        .context("Failed to get build env")?;
    let build_mount = build_dir_mount(&build_dir);

    let home_workdir = WorkDirectory::create(&ctx.workdir_parent)?;

    let home_mount = Mount {
        dest: PathBuf::from("/chariot/home"),
        kind: MountKind::Bind {
            from: home_workdir.path(),
            read_only: false,
            is_file: false,
        },
    };

    let ExecEnvSpec {
        inputs: ExecEnvInputs { source, sources, .. },
        ..
    } = spec;

    let mut merged_source_workdirs = Vec::new();
    let mut mappings = exec_env
        .sysroot()
        .into_iter()
        .map(|sysroot| (sysroot.path(), PathBuf::from(EXECENV_SYSROOT_DIRECTORY_PATH)))
        .collect::<Vec<_>>();
    let mut source_map_mounts = Vec::new();

    for (source, dest, paths) in iter::chain(
        sources
            .into_iter()
            .map(|(source, paths)| (source, PathBuf::from(EXECENV_SOURCES_DIRECTORY_PATH).join(&source.name), paths)),
        source.map(|(source, paths)| (source, PathBuf::from(EXECENV_SOURCE_DIRECTORY_PATH), paths)),
    ) {
        match lsp_options.source_mappings.iter().find(|(_, name)| name == &source.name) {
            Some((path, _)) => {
                let path = current_dir()?.join(path).canonicalize()?;
                source_map_mounts.push(Mount {
                    dest: dest.clone(),
                    kind: MountKind::Bind {
                        from: path.clone(),
                        read_only: true,
                        is_file: false,
                    },
                });
                mappings.push((path, dest));
            }
            None => {
                if paths.len() > 1 {
                    let source_merge_workdir = WorkDirectory::create(&ctx.workdir_parent)?;

                    eprintln!("Merging source `{}`", source.name);
                    ctx.rootfs.exec(
                        "/",
                        &vec![
                            &Mount {
                                dest: PathBuf::from("/chariot"),
                                kind: MountKind::FS {
                                    fstype: String::from("tmpfs"),
                                },
                            },
                            &Mount {
                                dest: PathBuf::from("/chariot/source"),
                                kind: MountKind::OverlayFS(Overlay {
                                    upper_directory: None,
                                    lower_directories: paths,
                                }),
                            },
                            &Mount {
                                dest: PathBuf::from("/chariot/merged"),
                                kind: MountKind::Bind {
                                    from: source_merge_workdir.path(),
                                    read_only: false,
                                    is_file: false,
                                },
                            },
                        ],
                        &HashMap::<&str, &str>::new(),
                        false,
                        false,
                        Some(&mut stderr()),
                        StderrTarget::Merge,
                        bash_command("cp -r /chariot/source /chariot/merged"),
                        None,
                        true,
                        None,
                        Vec::new(),
                    )?;

                    mappings.push((source_merge_workdir.path(), dest));

                    merged_source_workdirs.push(source_merge_workdir);
                } else {
                    if let SourceBase::Local(local) = &source.base
                        && paths.len() == 1
                    {
                        source_map_mounts.push(Mount {
                            dest: dest.clone(),
                            kind: MountKind::Bind {
                                from: local.original_path.clone(),
                                read_only: true,
                                is_file: false,
                            },
                        });

                        mappings.push((local.original_path.clone(), dest));
                    } else {
                        mappings.push((paths[0].clone(), dest));
                    }
                }
            }
        }
    }

    let script = match lsp_options.lsp {
        SupportedLsp::Clangd => format!(
            "clangd --background-index --clang-tidy --path-mappings \"{}\"",
            mappings
                .iter()
                .map(|(from, to)| format!("{}={}", from.to_string_lossy(), to.to_string_lossy()))
                .collect::<Vec<_>>()
                .join(",")
        ),
    };

    eprintln!("Running the LSP");
    let mut stderr_handle = stderr();
    let mut stdout_handle = stdout();
    exec_env.exec(
        EXECENV_BUILD_DIRECTORY_PATH,
        source_map_mounts.iter().chain([&build_mount, &home_mount]).collect(),
        &[("HOME", "/chariot/home"), ("XDG_CACHE_HOME", "/chariot/home/cache")],
        false,
        true,
        Some(&mut stdout_handle),
        StderrTarget::Capture(&mut stderr_handle),
        bash_command(&script),
    )?;

    Ok(())
}
