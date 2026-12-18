use std::{
    collections::{BTreeSet, HashMap},
    env,
    fs::read,
    io::{self, ErrorKind, Write, stdout},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

use anyhow::{Context, Result, bail};
use chariot_rootfs::{DEFAULT_MANIFESTS_URL, ManifestFetchSpec};
use clap::ValueEnum;
use console::{Term, measure_text_width, style};
use jiff::Timestamp;

use crate::{
    args::LogsOptions,
    cache::{Cache, logs::LogRun},
    cli_config::CliConfig,
    config::{ResolvedProfile, resolve_profile},
    reporter::{LogKind, LogRef},
};

const LIST_LIMIT: usize = 20;
const MIN_HASH_PREFIX: usize = 4;
const PKGSET_NAME_LENGTH: usize = 12;
const DEFAULT_PAGER: &str = "less";
const DEFAULT_LESS_FLAGS: &str = "FRX";

type Names = HashMap<(LogKind, String), String>;

struct Run<'a> {
    log: &'a LogRun,
    kind: LogKind,
    name: Option<String>,
}

impl Run<'_> {
    fn display_name(&self) -> &str {
        match self.kind {
            LogKind::Pkgset | LogKind::Depset => &self.log.hash[..self.log.hash.len().min(PKGSET_NAME_LENGTH)],
            _ => self.name.as_deref().unwrap_or(&self.log.hash),
        }
    }

    fn label(&self) -> String {
        format!("{} {}", self.kind.label(), self.display_name())
    }
}

pub fn run(options: LogsOptions, local_config: &CliConfig) -> Result<()> {
    let cache = Cache::get(&options.config_opts.cache)?;
    let everything = cache.logs().all_runs().context("Failed to read logs")?;

    if everything.is_empty() {
        bail!("No logs yet, they are kept of everything this cache builds");
    }

    let names = match resolve_profile(&cache, options.config_opts.clone(), local_config) {
        Ok(profile) => names(profile),
        Err(err) if options.name.as_deref().is_none_or(is_hash_prefix) => {
            eprintln!(
                "{}",
                style(format!("note: showing hashes instead of names, {:#}", err)).dim().for_stderr()
            );
            Names::new()
        }
        Err(err) => return Err(err.context("Failed to resolve the config to look up names")),
    };

    let mut runs: Vec<Run> = everything
        .iter()
        .filter_map(|log| {
            let kind = LogKind::from_key(&log.key)?;
            let name = names.get(&(kind, log.hash.clone())).cloned();

            Some(Run { log, kind, name })
        })
        .filter(|run| options.kind.is_none_or(|kind| run.kind == kind))
        .filter(|run| options.name.as_deref().is_none_or(|name| matches_name(run, name)))
        .collect();

    runs.sort_by(|a, b| b.log.order().cmp(&a.log.order()));

    if runs.is_empty() {
        bail!("{}", nothing_found(&options, &names));
    }

    if let Some(step) = &options.step {
        let latest = runs[0].label();
        let latest_steps = step_names(runs[0].log);
        runs.retain(|run| has_step(run.log, step));

        if runs.is_empty() {
            bail!("No run has a `{}` step, the steps of {} are: {}", step, latest, latest_steps);
        }
    }

    let print = (options.name.is_some() || options.run.is_some()) && !options.list;
    match print {
        true => print_run(&options, &runs),
        false => list_runs(&options, &runs),
    }
}

fn names(profile: ResolvedProfile) -> Names {
    let ResolvedProfile { project_config, config, .. } = profile;
    let mut names = Names::new();

    let mut insert = |log: LogRef, name: &str| {
        names.insert((log.kind, format!("{:x}", log.hash)), name.to_string());
    };

    for package in &config.packages {
        insert(LogRef::package(package), &package.name);
    }

    for source in &config.sources {
        insert(LogRef::source(source), &source.name);
    }

    let spec = ManifestFetchSpec {
        url: project_config.rootfs.url.unwrap_or(String::from(DEFAULT_MANIFESTS_URL)),
        version: project_config.rootfs.version,
        hash: project_config.rootfs.hash,
    };
    insert(LogRef::rootfs(&spec), &spec.version);

    names
}

fn print_run(options: &LogsOptions, runs: &[Run]) -> Result<()> {
    let index = options.run.unwrap_or(1) as usize - 1;
    let Some(run) = runs.get(index) else {
        bail!(
            "There {} only {} matching run{} kept",
            if runs.len() == 1 { "is" } else { "are" },
            runs.len(),
            if runs.len() == 1 { "" } else { "s" }
        );
    };

    let logs: Vec<&(String, PathBuf)> = run
        .log
        .logs
        .iter()
        .filter(|(name, _)| options.step.as_ref().is_none_or(|step| name == step))
        .collect();

    if options.path {
        for (_, path) in logs {
            println!("{}", path.display());
        }

        return Ok(());
    }

    if let Some(name) = &options.name
        && options.kind.is_none()
    {
        let others: BTreeSet<&str> = runs
            .iter()
            .filter(|other| other.kind != run.kind)
            .map(|other| other.kind.label())
            .collect();

        if !others.is_empty() {
            let others = others.into_iter().collect::<Vec<_>>().join(", ");
            eprintln!(
                "{}",
                style(format!(
                    "note: there are also logs of a {} named `{}`, pick one with --kind",
                    others, name
                ))
                .dim()
                .for_stderr()
            );
        }
    }

    let mut out = Output::open(options.no_pager);
    let result = write_run(&mut out, options, run, &logs);
    out.close();

    match result {
        Err(err) if err.kind() == ErrorKind::BrokenPipe => Ok(()),
        result => result.context("Failed to print logs"),
    }
}

fn write_run(out: &mut impl Write, options: &LogsOptions, run: &Run, logs: &[&(String, PathBuf)]) -> io::Result<()> {
    let running = match run.log.running {
        true => format!(" {}", style("running").cyan().for_stdout()),
        false => String::new(),
    };

    writeln!(
        out,
        "{}{} {}",
        style(run.label()).bold().for_stdout(),
        running,
        style(format!("· {}", age(run.log))).dim().for_stdout()
    )?;
    writeln!(out, "{}", style(run.log.path.display()).dim().for_stdout())?;

    for (step, path) in logs {
        writeln!(out)?;
        writeln!(out, "{}", style(format!("── {} {}", step, "─".repeat(40))).cyan().for_stdout())?;
        write_log(out, path, options.tail)?;
    }

    Ok(())
}

fn write_log(out: &mut impl Write, path: &Path, tail: Option<usize>) -> io::Result<()> {
    let data = read(path)?;

    let Some(tail) = tail else {
        out.write_all(&data)?;
        if !data.ends_with(b"\n") && !data.is_empty() {
            writeln!(out)?;
        }
        return Ok(());
    };

    let text = String::from_utf8_lossy(&data);
    let lines: Vec<&str> = text.lines().collect();
    let skipped = lines.len().saturating_sub(tail);

    if skipped > 0 {
        writeln!(out, "{}", style(format!("… {} earlier lines", skipped)).dim().for_stdout())?;
    }

    for line in &lines[skipped..] {
        writeln!(out, "{}", line)?;
    }

    Ok(())
}

fn list_runs(options: &LogsOptions, runs: &[Run]) -> Result<()> {
    let limit = match options.all || options.name.is_some() {
        true => runs.len(),
        false => LIST_LIMIT,
    };
    let shown = &runs[..runs.len().min(limit)];

    if options.path {
        for run in shown {
            println!("{}", run.log.path.display());
        }

        return Ok(());
    }

    let rows: Vec<[String; 5]> = shown
        .iter()
        .enumerate()
        .map(|(index, run)| {
            [
                (index + 1).to_string(),
                match run.log.running {
                    true => String::from("running"),
                    false => age(run.log),
                },
                run.kind.label().to_string(),
                run.display_name().to_string(),
                step_names(run.log),
            ]
        })
        .collect();

    let header = ["#", "WHEN", "KIND", "NAME", "STEPS"];
    let mut widths = header.map(measure_text_width);
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(measure_text_width(cell));
        }
    }

    let pad = |cell: &str, width: usize| format!("{}{}", cell, " ".repeat(width - measure_text_width(cell)));

    let header_line = header
        .iter()
        .zip(widths)
        .map(|(cell, width)| pad(cell, width))
        .collect::<Vec<_>>()
        .join("  ");
    println!("{}", style(header_line.trim_end()).bold().for_stdout());

    for (row, run) in rows.iter().zip(shown) {
        let cells: Vec<String> = row.iter().zip(widths).map(|(cell, width)| pad(cell, width)).collect();
        let when = match run.log.running {
            true => style(&cells[1]).cyan().for_stdout(),
            false => style(&cells[1]).dim().for_stdout(),
        };

        println!(
            "{}  {}  {}  {}  {}",
            style(&cells[0]).dim().for_stdout(),
            when,
            cells[2],
            style(&cells[3]).bold().for_stdout(),
            style(&row[4]).dim().for_stdout(),
        );
    }

    let hidden = runs.len() - shown.len();
    if hidden > 0 {
        println!("{}", style(format!("… {} older runs, show them with --all", hidden)).dim().for_stdout());
    }

    eprintln!(
        "{}",
        style(format!("print the logs of a run with `{}`", print_hint(options)))
            .dim()
            .for_stderr()
    );

    Ok(())
}

fn nothing_found(options: &LogsOptions, names: &Names) -> String {
    let Some(name) = &options.name else {
        return String::from("No logs of this kind");
    };

    let needle = name.to_lowercase();
    let similar: BTreeSet<&str> = names
        .values()
        .map(String::as_str)
        .filter(|candidate| candidate.to_lowercase().contains(&needle) || needle.contains(&candidate.to_lowercase()))
        .take(8)
        .collect();

    let mut message = format!(
        "No logs of `{}`, it was either never built by this cache, only taken from it as a cache hit or its logs were pruned",
        name
    );

    if !similar.is_empty() {
        message.push_str(&format!("\n\nsimilar names: {}", similar.into_iter().collect::<Vec<_>>().join(", ")));
    }

    message
}

fn print_hint(options: &LogsOptions) -> String {
    let mut command = vec![String::from("chariot logs")];
    command.extend(options.name.clone());
    command.extend(options.step.clone());
    command.extend(
        options
            .kind
            .and_then(|kind| kind.to_possible_value())
            .map(|kind| format!("-k {}", kind.get_name())),
    );

    command.push(String::from("-r <#>"));
    command.join(" ")
}

fn step_names(log: &LogRun) -> String {
    log.logs.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>().join(", ")
}

fn has_step(log: &LogRun, step: &str) -> bool {
    log.logs.iter().any(|(name, _)| name == step)
}

fn matches_name(run: &Run, name: &str) -> bool {
    if run.name.as_deref() == Some(name) {
        return true;
    }

    is_hash_prefix(name) && run.log.hash.starts_with(&name.to_lowercase())
}

fn is_hash_prefix(name: &str) -> bool {
    name.len() >= MIN_HASH_PREFIX && name.chars().all(|c| c.is_ascii_hexdigit())
}

fn age(run: &LogRun) -> String {
    let Some(started) = run.started() else {
        return String::from("?");
    };

    let seconds = Timestamp::now().duration_since(started).as_secs().max(0);
    match seconds {
        0..60 => String::from("just now"),
        60..3600 => format!("{}m ago", seconds / 60),
        3600..86400 => format!("{}h ago", seconds / 3600),
        86400..2592000 => format!("{}d ago", seconds / 86400),
        _ => started.strftime("%Y-%m-%d").to_string(),
    }
}

enum Output {
    Stdout(io::Stdout),
    Pager(Child),
}

impl Output {
    fn open(no_pager: bool) -> Self {
        if no_pager || !Term::stdout().is_term() {
            return Self::Stdout(stdout());
        }

        let pager = env::var("CHARIOT_PAGER")
            .or_else(|_| env::var("PAGER"))
            .ok()
            .filter(|pager| !pager.trim().is_empty())
            .unwrap_or_else(|| String::from(DEFAULT_PAGER));

        let mut parts = pager.split_whitespace();
        let Some(program) = parts.next() else {
            return Self::Stdout(stdout());
        };

        let mut command = Command::new(program);
        command.args(parts).stdin(Stdio::piped());

        if env::var_os("LESS").is_none() {
            command.env("LESS", DEFAULT_LESS_FLAGS);
        }

        match command.spawn() {
            Ok(child) => Self::Pager(child),
            Err(_) => Self::Stdout(stdout()),
        }
    }

    fn close(self) {
        if let Self::Pager(mut child) = self {
            drop(child.stdin.take());
            let _ = child.wait();
        }
    }
}

impl Write for Output {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Stdout(stdout) => stdout.write(buf),
            Self::Pager(child) => child.stdin.as_mut().expect("pager stdin is piped").write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Stdout(stdout) => stdout.flush(),
            Self::Pager(child) => child.stdin.as_mut().expect("pager stdin is piped").flush(),
        }
    }
}
