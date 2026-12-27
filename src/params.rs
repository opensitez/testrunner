//! Configured metadata for command drivers. Test sources can select a mode,
//! never an arbitrary command. Worker and batch drivers own their own parsing.
use crate::{project::Project, run::Mode};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{collections::BTreeMap, fs::File, io::Read, path::Path, process::Command};

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Params {
    mode_header: Option<String>,
    exit_header: Option<String>,
    units_header: Option<String>,
    suffixes: BTreeMap<String, String>,
    modes: BTreeMap<String, Settings>,
}
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    args: Vec<String>,
    env: BTreeMap<String, String>,
    expect_exit: Option<Expected>,
}
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Expected {
    Exact(u8),
    Nonzero(Nonzero),
}
#[derive(Debug, Deserialize)]
enum Nonzero {
    #[serde(rename = "nonzero")]
    Nonzero,
}
pub fn header(path: &Path) -> Result<String> {
    let mut bytes = Vec::new();
    File::open(path)?.take(16384).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes)
        .lines()
        .take(10)
        .collect::<Vec<_>>()
        .join("\n"))
}
fn field<'a>(text: &'a str, keyword: &Option<String>) -> Option<&'a str> {
    let key = keyword.as_ref()?;
    text.lines()
        .find_map(|line| line.split_once(key.as_str()).map(|(_, value)| value.trim()))
}
impl Params {
    pub fn validate(&self) -> Result<()> {
        for name in [&self.mode_header, &self.exit_header, &self.units_header]
            .into_iter()
            .flatten()
        {
            ensure!(!name.trim().is_empty(), "empty test_params header");
        }
        for (suffix, mode) in &self.suffixes {
            ensure!(
                !suffix.is_empty() && self.modes.contains_key(mode),
                "invalid test_params suffix {suffix:?} or mode {mode:?}"
            );
        }
        if self.mode_header.is_some() {
            ensure!(!self.modes.is_empty(), "mode_header requires modes");
        }
        Ok(())
    }
    pub fn prepare(&self, project: &Project, path: &Path) -> Result<(Command, Mode, i32)> {
        let text = if self.mode_header.is_some()
            || self.exit_header.is_some()
            || self.units_header.is_some()
        {
            header(path)?
        } else {
            String::new()
        };
        let key = field(&text, &self.mode_header).or_else(|| {
            self.suffixes
                .iter()
                .filter(|(suffix, _)| path.to_string_lossy().ends_with(suffix.as_str()))
                .max_by_key(|(suffix, _)| suffix.len())
                .map(|(_, name)| name.as_str())
        });
        let default = Settings::default();
        let settings = match key {
            Some(name) => self
                .modes
                .get(name)
                .with_context(|| format!("unknown test mode {name:?}"))?,
            None => &default,
        };
        let mut cmd = Command::new(&project.command[0]);
        cmd.envs(&project.env).envs(&settings.env);
        let mut inputs = vec![path.to_path_buf()];
        if let Some(units) = field(&text, &self.units_header) {
            for unit in units.split_whitespace() {
                let unit = Path::new(unit.trim_end_matches(','));
                ensure!(
                    !unit.as_os_str().is_empty() && unit.is_relative(),
                    "expected relative source paths"
                );
                inputs.push(path.parent().unwrap_or(Path::new(".")).join(unit));
            }
        }
        let mut inserted = false;
        for arg in &project.command[1..] {
            if arg == "{file}" {
                cmd.args(&settings.args).args(&inputs);
                inserted = true;
            } else {
                cmd.arg(arg);
            }
        }
        if !inserted {
            cmd.args(&settings.args).args(&inputs);
        }
        let (mode, exit) = match field(&text, &self.exit_header) {
            Some(value) => (
                Mode::Run,
                value.parse::<u8>().context("invalid expected exit code")? as i32,
            ),
            None => match settings.expect_exit {
                Some(Expected::Nonzero(_)) => (Mode::RunFail, 0),
                Some(Expected::Exact(n)) => (Mode::Run, n as i32),
                None => (Mode::Run, 0),
            },
        };
        Ok((cmd, mode, exit))
    }
}
