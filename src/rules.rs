//! Named project prerequisites. Resolve the graph before starting any processes.
pub(crate) mod expand;
use crate::{
    project::Project,
    services::{self, Ready, Service},
};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

#[derive(Debug, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum Suite {
    Path(PathBuf),
    Target {
        path: PathBuf,
        #[serde(default)]
        deps: Vec<String>,
    },
}

impl Suite {
    pub fn path(&self) -> &Path {
        match self {
            Self::Path(p) | Self::Target { path: p, .. } => p,
        }
    }

    fn deps(&self) -> &[String] {
        match self {
            Self::Path(_) => &[],
            Self::Target { deps, .. } => deps,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Copy,
    Symlink,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub action: Option<Action>,
    #[serde(default)]
    foreach: bool,
    #[serde(skip)]
    pub generated: bool,
    pub command: Option<Vec<String>>,
    pub cache: Option<bool>,
    #[serde(default)]
    pub srcs: Vec<String>,
    #[serde(default)]
    pub env_inputs: Vec<String>,
    #[serde(default)]
    pub deps: Vec<String>,
    #[serde(default)]
    pub inputs: Vec<PathBuf>,
    #[serde(default)]
    pub outputs: Vec<PathBuf>,
    pub timeout: Option<u64>,
    ready: Option<Ready>,
}

impl Rule {
    pub fn has_action(&self) -> bool {
        self.command.is_some() || self.action.is_some()
    }
    pub fn is_service(&self) -> bool {
        self.ready.is_some()
    }

    pub fn service(&self, name: &str) -> Option<Service> {
        Some(Service {
            ready: self.ready.clone()?,
            command: self.command.clone()?,
            name: name.to_owned(),
            timeout: self.timeout.unwrap_or(30),
        })
    }
}

// Compare declarations before building, including outputs that do not exist yet.
fn output_path(root: &Path, output: &Path) -> PathBuf {
    use std::path::Component;
    let mut path = PathBuf::new();
    for component in root.join(output).components() {
        match component {
            Component::CurDir => (),
            Component::ParentDir => {
                path.pop();
            }
            other => path.push(other),
        }
    }
    path
}

pub fn validate(config: &Project, root: &Path) -> Result<()> {
    let mut outputs = BTreeMap::new();
    for (name, rule) in &config.rules {
        ensure!(
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
            "invalid rule name {name:?}"
        );
        ensure!(
            !config.services.iter().any(|s| &s.name == name),
            "rule {name} conflicts with a service"
        );
        if rule.action.is_some() {
            ensure!(
                rule.command.is_none()
                    && !rule.is_service()
                    && rule.timeout.is_none()
                    && rule.outputs.len() == 1
                    && (!rule.inputs.is_empty() || !rule.srcs.is_empty()),
                "rule {name} needs one input and one output for copy or symlink, without command, ready or timeout"
            );
        } else if let Some(cmd) = &rule.command {
            ensure!(
                cmd.first().is_some_and(|s| !s.is_empty()) && rule.timeout != Some(0),
                "rule {name} requires a program and positive timeout"
            );
            ensure!(
                !rule.is_service() || rule.cache != Some(true),
                "service rule {name} cannot be cached"
            );
            for arg in cmd {
                ensure!(!arg.contains('\0'), "rule {name} has a NUL in its command");
            }
        } else {
            ensure!(
                rule.generated
                    || !rule.deps.is_empty()
                    || !rule.inputs.is_empty()
                    || !rule.srcs.is_empty(),
                "rule {name} requires a program, sources or dependencies"
            );
            ensure!(
                rule.timeout.is_none()
                    && rule.ready.is_none()
                    && rule.outputs.is_empty()
                    && rule.cache.is_none()
                    && rule.env_inputs.is_empty(),
                "group {name} only accepts deps, inputs and srcs"
            );
        }
        for pattern in &rule.srcs {
            ensure!(!pattern.is_empty(), "empty pattern in rule {name}");
            glob::Pattern::new(pattern)
                .with_context(|| format!("invalid glob {pattern:?} in rule {name}"))?;
        }
        for var in &rule.env_inputs {
            ensure!(
                !var.is_empty() && !var.contains(['=', '\0']),
                "invalid env_inputs in rule {name}"
            );
        }
        for path in rule.inputs.iter().chain(&rule.outputs) {
            ensure!(
                !path.as_os_str().is_empty(),
                "rule {name} has an empty path"
            );
        }
        for output in &rule.outputs {
            if let Some(other) = outputs.insert(output_path(root, output), name) {
                anyhow::bail!(
                    "rules {other} and {name} both declare output {}",
                    output.display()
                );
            }
        }
    }
    // Two writers must not race on a directory and one of its members.
    for (path, name) in &outputs {
        for parent in path.ancestors().skip(1) {
            if let Some(other) = outputs.get(parent) {
                ensure!(
                    name == other,
                    "rules {other} and {name} have overlapping outputs {} and {}",
                    parent.display(),
                    path.display()
                );
            }
        }
    }
    // Check unused rules and aliases too, so a typo cannot run half a build.
    for (name, suite) in &config.suites {
        ensure!(
            !suite.path().as_os_str().is_empty(),
            "suite {name} has an empty path"
        );
        for dep in suite.deps() {
            ensure!(
                config.rules.contains_key(dep),
                "suite {name} needs unknown rule {dep:?}"
            );
        }
    }
    order(
        config,
        config
            .deps
            .iter()
            .chain(config.rules.keys())
            .map(String::as_str),
    )?;
    Ok(())
}

// Iterative postorder traversal preserves declaration order in each deps array,
// handles diamonds once, and doesn't consume stack for deeply generated graphs.
fn order<'a>(config: &'a Project, roots: impl Iterator<Item = &'a str>) -> Result<Vec<&'a str>> {
    let mut done = BTreeSet::new();
    let mut visiting = BTreeSet::new();
    let mut ordered = vec![];
    let mut stack = vec![];
    let mut path = vec![];
    for root in roots {
        stack.push((root, false));
        while let Some((name, finish)) = stack.pop() {
            if finish {
                visiting.remove(name);
                path.pop();
                done.insert(name);
                ordered.push(name);
            } else if !done.contains(name) {
                let rule = config.rules.get(name).with_context(|| {
                    format!(
                        "unknown rule {name:?} required by {}",
                        path.last().copied().unwrap_or("project")
                    )
                })?;
                if !visiting.insert(name) {
                    path.push(name);
                    anyhow::bail!("rule dependency cycle: {}", path.join(" -> "));
                }
                path.push(name);
                stack.push((name, true));
                stack.extend(rule.deps.iter().rev().map(|d| (d.as_str(), false)));
            }
        }
    }
    Ok(ordered)
}

pub fn selected<'a>(config: &'a Project, targets: &[&String]) -> Result<Vec<&'a str>> {
    let deps = targets
        .iter()
        .filter_map(|t| config.suites.get(*t))
        .flat_map(Suite::deps);
    order(config, config.deps.iter().chain(deps).map(String::as_str))
}

pub fn describe(config: &Project, names: &[&str]) {
    for name in names {
        let rule = &config.rules[*name];
        let kind = if rule.is_service() {
            "service"
        } else if rule.action == Some(Action::Copy) {
            "copy"
        } else if rule.action == Some(Action::Symlink) {
            "symlink"
        } else if rule.command.is_some() {
            "command"
        } else if !rule.srcs.is_empty() || !rule.inputs.is_empty() {
            "filegroup"
        } else {
            "group"
        };
        let detail = match &rule.command {
            Some(cmd) => cmd.join(" "),
            None => rule
                .inputs
                .iter()
                .map(|p| p.display().to_string())
                .chain(rule.srcs.iter().cloned())
                .chain(rule.deps.iter().cloned())
                .collect::<Vec<_>>()
                .join(" "),
        };
        let detail = if rule.action.is_some() || (rule.generated && rule.has_action()) {
            format!(
                "{} [{} -> {}]",
                detail,
                rule.inputs
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
                rule.outputs
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        } else {
            detail
        };
        println!("Rule {name} ({kind}): {detail}");
    }
}

pub fn build(args: &[String]) -> Result<()> {
    let mut config = Project::load(args)?;
    ensure!(
        config.config_file.is_some(),
        "build requires a testrunner.json file or --config FILE"
    );
    let targets = crate::positionals(args);
    ensure!(!targets.is_empty(), "build requires a rule name");
    // A standalone build has no test lifecycle. Only its explicit prerequisites run.
    config.setup.clear();
    config.teardown.clear();
    config.services.clear();
    let names = order(&config, targets.iter().map(|s| s.as_str()))?;
    if args.iter().any(|a| a == "--list") {
        describe(&config, &names);
        return Ok(());
    }
    crate::safety::configure(config.memory_limit_mb.unwrap_or(512));
    services::with_services(&config, &config.results_dir(args), false, &names, |s| {
        s.check()
    })
}

pub fn clean(args: &[String]) -> Result<()> {
    let config = Project::load_rules(args, true)?;
    ensure!(
        config.config_file.is_some(),
        "clean requires a project config"
    );
    let targets = crate::positionals(args);
    let names = if targets.is_empty() {
        order(&config, config.rules.keys().map(String::as_str))?
    } else {
        order(&config, targets.iter().map(|s| s.as_str()))?
    };
    services::cache::clean(
        &config,
        &config.results_dir(args),
        &names,
        args.iter().any(|s| s == "--list"),
    )
}
