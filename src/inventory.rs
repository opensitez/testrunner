//! Freeze the exact strings passed to drivers, including generated URLs.
use crate::{cli, flag, model::TestResult, project::Project, report, services::Services};
use anyhow::{Context, Result, ensure};
use std::{
    collections::HashMap,
    fs::File,
    io::{BufReader, Write},
    path::{Path, PathBuf},
};

pub struct Inventory {
    pub roots: Vec<PathBuf>,
    pub files: Vec<PathBuf>,
    pub owner: HashMap<PathBuf, usize>,
}

impl Inventory {
    pub fn select(
        config: &Project,
        args: &[String],
        targets: &[&String],
        root: &Path,
        services: &mut Services,
        timeout: u64,
        runtime: &str,
    ) -> Result<Self> {
        let mut roots = Vec::new();
        let mut files = Vec::new();
        let mut owner = HashMap::new();
        let failed = args.iter().any(|a| a == "--failed");
        let mut add = |file: PathBuf, idx: usize| {
            if let std::collections::hash_map::Entry::Vacant(entry) = owner.entry(file.clone()) {
                entry.insert(idx);
                files.push(file);
            }
        };
        if let Some(input) = flag(args, "--manifest") {
            ensure!(targets.is_empty(), "--manifest replaces the target list");
            let path = config.caller.join(input);
            let mut reader = BufReader::new(
                File::open(&path).with_context(|| format!("opening {}", path.display()))?,
            );
            roots.push(PathBuf::from(input));
            for file in crate::project::discover(&mut reader)? {
                add(file, 0);
            }
        } else if failed || flag(args, "--rerun").is_some() {
            ensure!(targets.is_empty(), "report replay replaces the target list");
            let (path, report) = if let Some(input) = flag(args, "--rerun") {
                let path = config.caller.join(input);
                let report =
                    report::load(&path).with_context(|| format!("loading {}", path.display()))?;
                (path, report)
            } else {
                report::latest_previous(&config.results_dir(args), runtime, Path::new(""))
                    .context("no previous JSON report for this runtime, run with --json first")?
            };
            eprintln!("[testrunner] replaying {}", path.display());
            roots.push(PathBuf::from(if failed { "failed" } else { "rerun" }));
            for case in report.executions {
                if !failed
                    || matches!(
                        case.result,
                        TestResult::Fail | TestResult::Timeout | TestResult::Error
                    )
                {
                    add(case.path, 0);
                }
            }
        } else {
            ensure!(!targets.is_empty(), "no suites or paths given");
            for target in targets {
                roots.push(config.resolve(target, root).with_context(|| {
                    format!(
                        "no such suite or path: `{target}` (looked for it and for {}/{target})",
                        root.display()
                    )
                })?);
            }
            for (idx, dir) in roots.iter().enumerate() {
                for file in services.supervise(None, || config.collect(dir, timeout))? {
                    add(file, idx);
                }
            }
        }
        services.check()?;
        files.sort();
        ensure!(!files.is_empty() || failed, "no test files found");
        if let Some(spec) = flag(args, "--shard") {
            let (index, total) = cli::shard(spec)?;
            files = files.into_iter().skip(index - 1).step_by(total).collect();
            owner.retain(|p, _| files.binary_search(p).is_ok());
        }
        if config.protocol == crate::project::Protocol::Worker
            || flag(args, "--write-manifest").is_some()
            || flag(args, "--manifest").is_some()
            || failed
            || flag(args, "--rerun").is_some()
        {
            for file in &files {
                ensure!(
                    file.to_str().is_some_and(|s| !s.is_empty()
                        && s.len() <= 1024 * 1024
                        && !s.contains(['\r', '\n', '\0'])),
                    "invalid worker path (expected one UTF-8 line up to 1 MiB): {file:?}"
                );
            }
        }
        if let Some(out) = flag(args, "--write-manifest") {
            let path = config.caller.join(out);
            let mut writer = std::io::BufWriter::new(
                File::create_new(&path)
                    .with_context(|| format!("creating {} (choose a new file)", path.display()))?,
            );
            for file in &files {
                writeln!(writer, "{}", file.display())?;
            }
            writer.flush()?;
        }
        Ok(Self {
            roots,
            files,
            owner,
        })
    }
}
