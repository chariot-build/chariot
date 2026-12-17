use std::{collections::BTreeSet, io::stdout, sync::Arc};

use anyhow::{Context, Result, bail};
use chariot_rootfs::{CachedPkgSet, ManifestFetchSpec, PkgSet, PkgSetState, RootFS};

use crate::args::{PkgsetCommand, RootFSCommand, RootFSOptions};

pub fn run(options: RootFSOptions) -> Result<()> {
    let RootFSOptions {
        rootfs: rootfs_path,
        command,
    } = options;

    if let RootFSCommand::Init { url, version, hash } = command {
        let spec = ManifestFetchSpec { url, version, hash };
        RootFS::init(&rootfs_path, &spec, &mut stdout())?;
        println!("rootfs initialized at {}", rootfs_path.display());
        return Ok(());
    }

    let rootfs = match RootFS::get(&rootfs_path)? {
        Some(r) => r,
        None => bail!("no intact rootfs found at {}", rootfs_path.display()),
    };

    let rootfs = Arc::new(rootfs);

    match command {
        RootFSCommand::Init { .. } => {}
        RootFSCommand::Status => {
            let spec = rootfs.get_manifest_spec();
            println!("path:    {}", rootfs_path.display());
            println!("url:     {}", spec.url);
            println!("version: {}", spec.version);
            println!("hash:    {}", spec.hash);
        }
        RootFSCommand::Pkgset(PkgsetCommand::List) => {
            let pkgsets = rootfs.list_pkgsets()?;
            if pkgsets.is_empty() {
                println!("no cached package sets");
                return Ok(());
            }
            println!("{:<14} {:<12} {:<14} {:<6} {:<12} packages", "id", "state", "base", "depth", "size");
            println!("{}", "-".repeat(76));

            for ps in &pkgsets {
                let mut depth = 0;
                let mut base = ps.base;

                while let Some(hash) = base
                    && depth < pkgsets.len() as u64
                {
                    let Some(record) = pkgsets.iter().find(|o| o.hash == hash) else {
                        break;
                    };

                    depth += 1;
                    base = record.base;
                }

                println!(
                    "{:<14} {:<12} {:<14} {:<6} {:<12} {}",
                    abbreviate_hash(ps.hash),
                    match ps.state {
                        PkgSetState::Deduplicated => "deduped",
                        PkgSetState::Installed => "cached",
                        PkgSetState::Uninitialized => "uninitialized",
                    },
                    ps.base.map(abbreviate_hash).unwrap_or(String::new()),
                    depth,
                    ps.size.map_or(String::from("unknown"), |size| format_size(size)),
                    ps.packages.iter().map(|str| str.as_ref()).collect::<Vec<_>>().join(", "),
                );
            }
        }
        RootFSCommand::Pkgset(PkgsetCommand::Cache { packages }) => {
            CachedPkgSet::get(&rootfs, PkgSet::new(None, &BTreeSet::from_iter(packages.iter())).as_deref(), &|_| {
                Box::new(stdout())
            })
            .context("failed to get cached package set")?;
        }
        RootFSCommand::Purge => {
            let (total, removed, in_use) = rootfs.prune_pkgsets(|_| true)?;
            println!("purged {removed}/{total} package sets ({in_use} in use, skipped)");
            rootfs.purge_package_cache(&mut stdout()).context("failed to purge package cache")?;
            println!("purged package cache");
        }
    }

    Ok(())
}

fn format_size(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = UNITS[0];
    for &u in &UNITS[1..] {
        if value < 1024.0 {
            break;
        }
        value /= 1024.0;
        unit = u;
    }
    if unit == "B" { format!("{bytes}B") } else { format!("{value:.1}{unit}") }
}

fn abbreviate_hash(hash: u128) -> String {
    format!("{hash:x}").chars().take(12).collect()
}
