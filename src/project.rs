//! Project-specific selection and commands. No project crates are linked.
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use wait_timeout::ChildExt;

#[derive(Default, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    #[default]
    Command,
    Jsonl,
    #[serde(alias = "worker")]
    Ready,
    #[serde(alias = "persistent_worker")]
    Bazel,
}

impl Protocol {
    pub fn persistent(&self) -> bool {
        matches!(self, Self::Ready | Self::Bazel)
    }
}

#[derive(Debug, Copy, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum BazelFormat {
    #[serde(alias = "protobuf")]
    Proto,
    Json,
}

#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ResultFormat {
    #[default]
    Exit,
    Tap,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    #[serde(skip)]
    pub caller: PathBuf,
    #[serde(skip)]
    pub config_file: Option<PathBuf>,
    #[serde(skip)]
    pub root: PathBuf,
    #[serde(skip)]
    test_root: Option<PathBuf>,
    pub protocol: Protocol,
    pub command: Vec<String>,
    #[serde(default)]
    pub result_adapter: Option<Vec<String>>,
    #[serde(default)]
    pub result_format: ResultFormat,
    #[serde(default)]
    pub test_params: Option<crate::params::Params>,
    #[serde(default)]
    pub tests: Option<PathBuf>,
    #[serde(default)]
    pub suites: BTreeMap<String, crate::rules::Suite>,
    #[serde(default)]
    pub rules: BTreeMap<String, crate::rules::Rule>,
    #[serde(default)]
    pub deps: Vec<String>,
    #[serde(default)]
    pub extensions: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub discovery_command: Option<Vec<String>>,
    #[serde(default)]
    pub discovery_timeout: Option<u64>,
    #[serde(default)]
    pub setup: Vec<Vec<String>>,
    #[serde(default)]
    pub services: Vec<crate::services::Service>,
    #[serde(default)]
    pub teardown: Vec<Vec<String>>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub batch_size: Option<usize>,
    #[serde(default)]
    pub jobs: Option<usize>,
    pub rule_jobs: Option<usize>,
    #[serde(skip)]
    pub rebuild: bool,
    #[serde(skip)]
    pub explain: bool,
    #[serde(default)]
    pub worker_spares: usize,
    #[serde(default)]
    pub worker_concurrency: Option<usize>,
    #[serde(default)]
    pub worker_cancellation: bool,
    #[serde(default)]
    pub bazel_ready: bool,
    #[serde(default)]
    pub bazel_format: Option<BazelFormat>,
    #[serde(default)]
    pub bazel_args: Option<Vec<String>>,
    #[serde(default)]
    pub marker: Option<String>,
    #[serde(default)]
    pub directory_suites: bool,
    #[serde(default)]
    pub timeout: Option<u64>,
    #[serde(default)]
    pub memory_limit_mb: Option<u64>,
    #[serde(default)]
    pub results: Option<PathBuf>,
}

impl Project {
    pub fn worker_width(&self) -> usize {
        self.worker_concurrency.unwrap_or(1)
    }

    pub fn check_worker_width(&self) -> Result<()> {
        ensure!(
            (1..=64).contains(&self.worker_width()),
            "worker_concurrency must be 1..64"
        );
        ensure!(
            self.worker_width() == 1 || self.protocol.persistent(),
            "worker_concurrency requires a ready or bazel worker"
        );
        Ok(())
    }

    pub fn bazel_format(&self) -> BazelFormat {
        self.bazel_format.unwrap_or_else(|| {
            if self
                .command
                .iter()
                .any(|arg| arg == "--worker_protocol=json")
            {
                BazelFormat::Json
            } else {
                BazelFormat::Proto
            }
        })
    }

    pub fn load(args: &[String]) -> Result<Self> {
        Self::load_rules(args, false)
    }

    pub fn load_rules(args: &[String], cleaning: bool) -> Result<Self> {
        let explicit = crate::flag(args, "--config");
        ensure!(
            explicit.is_some() || !args.iter().any(|a| a == "--config"),
            "--config needs a file"
        );
        let path = match explicit {
            Some(path) => Some(PathBuf::from(path)),
            None => std::env::current_dir()?
                .ancestors()
                .map(|p| p.join("testrunner.json"))
                .find(|p| p.is_file()),
        };
        let Some(path) = path.as_deref() else {
            ensure!(
                !args.iter().any(|arg| arg == "--profile"),
                "--profile requires a project config"
            );
            let cwd = std::env::current_dir()?;

            return Ok(Self {
                caller: cwd.clone(),
                root: cwd,
                protocol: Protocol::Command,
                ..Self::default()
            });
        };
        let mut config: Self = crate::profiles::parse(
            args,
            &std::fs::read(path).with_context(|| format!("reading {}", path.display()))?,
        )
        .with_context(|| format!("parsing {}", path.display()))?;
        ensure!(
            config.command.first().is_some_and(|s| !s.is_empty())
                || (config.command.is_empty()
                    && !config.rules.is_empty()
                    && config.protocol == Protocol::Command),
            "command requires a program"
        );
        ensure!(
            config.jobs != Some(0) && config.timeout != Some(0),
            "jobs and timeout must be positive"
        );
        ensure!(
            (1..=4096).contains(&config.batch_size.unwrap_or(1)),
            "batch_size must be 1..4096"
        );
        for token in ["{file}", "{files}", "{target}"] {
            if config.command.iter().any(|arg| arg == token) {
                ensure!(
                    matches!(
                        (token, &config.protocol),
                        ("{file}", Protocol::Command) | ("{files}", Protocol::Jsonl)
                    ),
                    "invalid command placeholder {token} for {:?}",
                    config.protocol
                );
            }
        }
        ensure!(
            (!config.bazel_ready && config.bazel_format.is_none() && config.bazel_args.is_none())
                || config.protocol == Protocol::Bazel,
            "bazel_ready, bazel_format and bazel_args require the bazel protocol"
        );
        if let Some(args) = &config.bazel_args {
            ensure!(
                args.iter().any(|s| s.contains("{file}"))
                    && !args
                        .iter()
                        .any(|s| s.contains("{files}") || s.contains("{target}")),
                "bazel_args requires a {{file}} placeholder and accepts one case per request"
            );
        }
        config.check_worker_width()?;
        ensure!(
            !config.worker_cancellation || config.protocol.persistent(),
            "worker_cancellation requires a ready or bazel worker"
        );
        if config.protocol.persistent() {
            ensure!(
                config.batch_size.is_none(),
                "worker protocol takes one path at a time, remove batch_size"
            );
        }
        ensure!(
            config.worker_spares <= 64
                && (config.worker_spares == 0 || config.protocol.persistent()),
            "worker_spares requires a worker driver and must be at most 64"
        );
        ensure!(
            config.marker.as_ref().is_none_or(|m| !m.is_empty()),
            "empty marker"
        );
        if let Some(params) = &config.test_params {
            ensure!(
                config.protocol == Protocol::Command && config.result_adapter.is_none(),
                "test_params requires a command driver with exit-code verdicts"
            );
            params.validate()?;
        }
        if let Some(argv) = &config.result_adapter {
            ensure!(
                config.protocol == Protocol::Command,
                "result_adapter requires command protocol"
            );
            ensure!(
                argv.first().is_some_and(|s| !s.is_empty()),
                "result_adapter requires a program"
            );
        }
        if let Some(argv) = &config.discovery_command {
            ensure!(
                argv.first().is_some_and(|s| !s.is_empty()),
                "discovery_command requires a program"
            );
        }
        ensure!(
            config.discovery_timeout != Some(0),
            "discovery_timeout must be positive"
        );
        ensure!(config.rule_jobs != Some(0), "rule_jobs must be positive");
        config.rule_jobs = crate::flag(args, "--rule-jobs")
            .and_then(|s| s.parse().ok())
            .or(config.rule_jobs)
            .or_else(|| crate::flag(args, "-j").and_then(|s| s.parse().ok()))
            .or(config.jobs);
        config.rebuild = args.iter().any(|a| a == "--rebuild");
        let project_dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        config.explain = args.iter().any(|a| a == "--explain");
        config.caller = std::env::current_dir()?;
        config.config_file = Some(path.canonicalize()?);
        // Resolve all relative paths, reports and executables consistently.
        std::env::set_current_dir(project_dir)?;
        config.root = std::env::current_dir()?;
        let clean_dir = cleaning.then(|| config.results_dir(args));
        crate::rules::expand::foreach(&mut config, clean_dir.as_deref())?;
        crate::rules::validate(&config, &config.root)?;
        crate::services::validate(&config)?;
        Ok(config)
    }

    pub fn results_dir(&self, args: &[String]) -> PathBuf {
        crate::flag(args, "--results")
            .map(PathBuf::from)
            .or_else(|| self.results.clone())
            .unwrap_or_else(|| "results/testrunner".into())
    }

    pub fn resolve(&self, arg: &str, root: &Path) -> Option<PathBuf> {
        if let Some(alias) = self.suites.get(arg) {
            return Some(alias.path().to_path_buf());
        }
        if let Some(path) = self.resolve_path(arg, root) {
            return Some(path);
        }
        // A URL variant is an opaque suffix for discovery and execution.
        // Resolve the existing base file without interpreting slashes in
        // queries or fragments as additional directory components.
        self.discovery_command.as_ref()?;
        let (base, suffix) = arg.split_at(arg.find(['?', '#'])?);
        let mut path = self.resolve_path(base, root)?;
        if !path.is_file() {
            return None;
        }
        path.as_mut_os_string().push(suffix);
        Some(path)
    }

    fn resolve_path(&self, arg: &str, root: &Path) -> Option<PathBuf> {
        let local = self.caller.join(arg);
        if self.caller != self.root && local.exists() && !Path::new(arg).is_absolute() {
            let local = local.canonicalize().ok()?;
            let relative = local.strip_prefix(&self.root).unwrap_or(&local);
            return Some(if relative.as_os_str().is_empty() {
                ".".into()
            } else {
                relative.to_owned()
            });
        }
        crate::suites::resolve(arg, root)
    }

    // Cache once per run. Drivers can return fully qualified paths (Test262)
    // or paths relative to the project (wcdriver). Never change argv or the
    // original path used to match each JSONL record.
    pub fn set_test_root(&mut self, root: &Path) {
        self.test_root = root.canonicalize().ok();
        self.tests = Some(root.to_owned());
    }

    pub fn identity<'a>(&self, path: &'a Path) -> &'a Path {
        for prefix in [
            self.test_root.as_deref(),
            self.tests.as_deref(),
            Some(&self.root),
        ]
        .into_iter()
        .flatten()
        {
            if let Ok(relative) = path.strip_prefix(prefix) {
                if !relative.as_os_str().is_empty() {
                    return relative;
                }
            }
        }
        path
    }

    pub fn collect(&self, root: &Path, timeout: u64) -> Result<Vec<PathBuf>> {
        if let Some(argv) = &self.discovery_command {
            let mut cmd = self.command_for(argv, &[root], "{target}");
            let mut child = crate::safety::spawn(cmd.stdin(Stdio::null()).stdout(Stdio::piped()))?;
            let mut output = BufReader::new(child.stdout.take().unwrap());
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            std::thread::Builder::new().spawn(move || {
                let _ = tx.send(discover(&mut output));
            })?;
            let start = Instant::now();
            let limit = Duration::from_secs(self.discovery_timeout.unwrap_or(timeout));
            let paths = rx.recv_timeout(limit).with_context(|| {
                format!("discovery interrupted or timed out for {}", root.display())
            })??;
            let status = child
                .wait_timeout(limit.saturating_sub(start.elapsed()))?
                .with_context(|| format!("discovery timed out for {}", root.display()))?;
            ensure!(status.success(), "discovery failed for {}", root.display());
            return Ok(paths);
        }
        if root.is_file() {
            return Ok(vec![root.to_owned()]);
        }
        let mut paths = Vec::new();
        for entry in walkdir::WalkDir::new(root)
            .into_iter()
            .filter_entry(|entry| {
                !self
                    .exclude
                    .iter()
                    .any(|part| entry.file_name().to_string_lossy().contains(part))
            })
        {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type().is_file()
                && (self.extensions.is_empty()
                    || self
                        .extensions
                        .iter()
                        .any(|ext| path.extension().is_some_and(|v| v == ext.as_str())))
            {
                if let Some(marker) = &self.marker {
                    if !crate::params::header(path)?.contains(marker) {
                        continue;
                    }
                }
                paths.push(path.to_owned());
            }
        }
        paths.sort();
        Ok(paths)
    }

    pub fn command_for(&self, argv: &[String], files: &[&Path], token: &str) -> Command {
        let mut cmd = Command::new(&argv[0]);
        cmd.envs(&self.env);
        let mut inserted = false;
        for arg in &argv[1..] {
            if arg == token {
                cmd.args(files);
                inserted = true;
            } else {
                cmd.arg(arg);
            }
        }
        if !inserted {
            cmd.args(files);
        }
        cmd
    }
}

pub fn discover(output: &mut impl std::io::BufRead) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    let mut line = Vec::new();
    while let Some(chunk) = crate::output::read_event(output)? {
        ensure!(
            line.len() + chunk.bytes.len() <= 1024 * 1024 + 2,
            "discovered path longer than 1 MiB"
        );
        line.extend(chunk.bytes);
        if chunk.end_of_line {
            let path = std::str::from_utf8(&line)?.trim_end_matches(['\r', '\n']);
            ensure!(
                path.len() <= 1024 * 1024 && !path.contains(['\0', '\r']),
                "invalid discovery path"
            );
            if !path.is_empty() {
                paths.push(PathBuf::from(path));
            }
            line.clear();
        }
    }
    if !line.is_empty() {
        ensure!(
            line.len() <= 1024 * 1024 && !line.contains(&0) && !line.contains(&13),
            "invalid discovery path"
        );
        paths.push(PathBuf::from(String::from_utf8(line)?));
    }
    Ok(paths)
}
