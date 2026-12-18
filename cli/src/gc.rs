use std::{
    collections::HashSet,
    io::Write,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use chariot_core::resolve_effective_hashes;
use chariot_rootfs::RootFS;

use crate::{cache::Cache, cli_config::GcConfig};

pub enum Sweep {
    All,
    Unreferenced,
}

pub enum ProfileSweep {
    All,
    UnusedFor(Duration),
}

pub struct LogsSweep {
    max_age: Option<Duration>,
    keep: Option<usize>,
}

#[derive(Clone, Copy)]
pub struct PurgeTargets {
    pub profiles: bool,
    pub store: bool,
    pub build_dirs: bool,
    pub logs: bool,
    pub depsets: bool,
    pub pkgsets: bool,
    pub package_cache: bool,
}

pub struct GcPlan {
    pub profiles: Option<ProfileSweep>,
    pub store: Option<Sweep>,
    pub build_dirs: Option<Sweep>,
    pub logs: Option<LogsSweep>,
    pub depsets: Option<Sweep>,
    pub pkgsets: Option<Sweep>,
    pub package_cache: bool,
}

#[derive(Default)]
pub struct GcReport {
    pub profiles: Option<usize>,
    pub store: Option<usize>,
    pub build_dirs: Option<usize>,
    pub logs: Option<usize>,
    pub depsets: Option<usize>,
    pub pkgsets: Option<(usize, usize, usize)>,
    pub package_cache: Option<bool>,
}

impl GcPlan {
    pub fn from_config(config: &GcConfig) -> Self {
        Self {
            profiles: config.profiles().map(ProfileSweep::UnusedFor),
            store: config.store().then_some(Sweep::Unreferenced),
            build_dirs: config.build_dirs().then_some(Sweep::Unreferenced),
            logs: config.logs().map(|logs| LogsSweep {
                max_age: logs.max_age,
                keep: logs.keep,
            }),
            depsets: Some(Sweep::Unreferenced),
            pkgsets: Some(Sweep::Unreferenced),
            package_cache: config.package_cache(),
        }
    }

    pub fn auto(config: &GcConfig) -> Self {
        Self {
            package_cache: false,
            ..Self::from_config(config)
        }
    }

    pub fn purge(targets: PurgeTargets) -> Self {
        Self {
            profiles: targets.profiles.then_some(ProfileSweep::All),
            store: targets.store.then_some(Sweep::All),
            build_dirs: targets.build_dirs.then_some(Sweep::All),
            logs: targets.logs.then_some(LogsSweep {
                max_age: Some(Duration::ZERO),
                keep: Some(0),
            }),
            depsets: targets.depsets.then_some(Sweep::All),
            pkgsets: targets.pkgsets.then_some(Sweep::All),
            package_cache: targets.package_cache,
        }
    }

    pub fn touches_cache(&self) -> bool {
        self.profiles.is_some() || self.store.is_some() || self.build_dirs.is_some() || self.logs.is_some() || self.depsets.is_some()
    }

    pub fn touches_rootfs(&self) -> bool {
        self.pkgsets.is_some() || self.package_cache
    }
}

pub fn collect(plan: &GcPlan, cache: &Cache, rootfs: &RootFS, logger: &mut dyn Write) -> Result<GcReport> {
    let mut report = GcReport::default();
    collect_profiles(plan, cache, &mut report)?;
    collect_cache(plan, cache, &mut report)?;
    collect_rootfs(plan, rootfs, logger, &mut report)?;
    Ok(report)
}

pub fn collect_profiles(plan: &GcPlan, cache: &Cache, report: &mut GcReport) -> Result<()> {
    let removed = match plan.profiles {
        None => return Ok(()),
        Some(ProfileSweep::All) => cache.1.remove_profiles(None)?,
        Some(ProfileSweep::UnusedFor(max_age)) => {
            let cutoff = SystemTime::now().checked_sub(max_age).unwrap_or(UNIX_EPOCH);
            cache.1.remove_profiles(Some(cutoff))?
        }
    };

    report.profiles = Some(removed);
    Ok(())
}

pub fn collect_cache(plan: &GcPlan, cache: &Cache, report: &mut GcReport) -> Result<()> {
    if let Some(sweep) = &plan.store {
        let store = cache.open_store()?;
        let ledger = cache.open_ledger()?;

        let live_hashes = match sweep {
            Sweep::All => HashSet::new(),
            Sweep::Unreferenced => cache.1.all_cached_hashes()?,
        };
        let live_refs = live_hashes.iter().map(|(cat, hash)| (cat.as_str(), *hash)).collect::<HashSet<_>>();
        let live_entries = resolve_effective_hashes(&ledger, live_refs.iter().copied())?;

        report.store = Some(store.prune(&live_entries).context("Failed to prune store")?);
        ledger.prune(&live_refs).context("Failed to prune ledger")?;
    }

    if let Some(sweep) = &plan.build_dirs {
        let live_packages = match sweep {
            Sweep::All => HashSet::new(),
            Sweep::Unreferenced => cache.1.all_cached_packages()?,
        };

        report.build_dirs = Some(
            cache
                .open_build_cache()?
                .prune(&live_packages)
                .context("Failed to prune build directories")?,
        );
    }

    if let Some(sweep) = &plan.depsets {
        let live_hashes = match sweep {
            Sweep::All => HashSet::new(),
            Sweep::Unreferenced => cache.1.all_cached_hashes()?,
        };
        let live_refs = live_hashes.iter().map(|(cat, hash)| (cat.as_str(), *hash)).collect::<HashSet<_>>();

        report.depsets = Some(
            cache
                .open_depset_cache(false)?
                .prune(&live_refs)
                .context("Failed to prune dependency sets")?,
        );
    }

    if let Some(sweep) = &plan.logs {
        report.logs = Some(cache.logs().prune(sweep.max_age, sweep.keep).context("Failed to prune logs")?);
    }

    Ok(())
}

pub fn collect_rootfs(plan: &GcPlan, rootfs: &RootFS, logger: &mut dyn Write, report: &mut GcReport) -> Result<()> {
    if let Some(sweep) = &plan.pkgsets {
        let collect_all = matches!(sweep, Sweep::All);
        report.pkgsets = Some(rootfs.prune_pkgsets(|_| collect_all).context("Failed to prune package sets")?);
    }

    if plan.package_cache {
        report.package_cache = Some(rootfs.purge_package_cache(logger).context("Failed to purge package cache")?);
    }

    Ok(())
}

impl GcReport {
    pub fn print(&self) {
        if let Some(removed) = self.profiles {
            println!("profiles:      removed {removed}");
        }
        if let Some(removed) = self.store {
            println!("store:         removed {removed} entries");
        }
        if let Some(removed) = self.build_dirs {
            println!("build dirs:    removed {removed}");
        }
        if let Some(removed) = self.depsets {
            println!("dep sets:      removed {removed}");
        }
        if let Some(removed) = self.logs {
            println!("logs:          removed {removed} runs");
        }
        if let Some((total, removed, in_use)) = self.pkgsets {
            println!("package sets:  removed {removed}/{total} ({in_use} in use, skipped)");
        }
        match self.package_cache {
            Some(true) => println!("package cache: purged"),
            Some(false) => println!("package cache: rootfs in use, skipped"),
            None => {}
        }
    }
}
