//! Local, content-based rule stamps. The cache never stores the output files.
use crate::{project::Project, rules::Rule};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Clone)]
pub(super) struct Product {
    pub files: Vec<PathBuf>,
    pub stamp: Option<[u8; 32]>,
}

pub(super) fn sources(rule: &Rule) -> Result<Vec<PathBuf>> {
    let files = crate::rules::expand::sources(rule, false)?;
    for path in &files {
        ensure!(path.try_exists()?, "missing input {}", path.display());
    }
    Ok(files)
}

pub(super) fn unique(files: &mut Vec<PathBuf>) {
    let mut seen = HashSet::new();
    files.retain(|p| seen.insert(p.clone()));
}

pub(super) fn expand(
    cmd: &[String],
    inputs: &[PathBuf],
    outputs: &[PathBuf],
    deps: &[PathBuf],
) -> Result<Vec<String>> {
    let mut args = vec![cmd[0].clone()];
    for token in &cmd[1..] {
        let paths = match token.as_str() {
            "{input}" | "{inputs}" => inputs,
            "{output}" | "{outputs}" => outputs,
            "{deps}" => deps,
            _ => {
                args.push(token.clone());
                continue;
            }
        };
        if matches!(token.as_str(), "{input}" | "{output}") {
            ensure!(paths.len() == 1, "{token} requires exactly one path");
        }
        for path in paths {
            args.push(path.to_str().context("non-UTF-8 rule argument")?.to_owned());
        }
    }
    Ok(args)
}

fn field(hash: &mut Sha256, data: &[u8]) {
    hash.update((data.len() as u64).to_le_bytes());
    hash.update(data);
}

fn files(hash: &mut Sha256, paths: &[PathBuf]) -> Result<()> {
    for path in paths {
        field(hash, path.as_os_str().as_encoded_bytes());
        for entry in walkdir::WalkDir::new(path)
            .follow_links(true)
            .sort_by_file_name()
        {
            let entry = entry?;
            let meta = entry.metadata()?;
            ensure!(
                meta.is_file() || meta.is_dir(),
                "cannot fingerprint {}",
                entry.path().display()
            );
            field(hash, entry.path().as_os_str().as_encoded_bytes());
            hash.update([meta.is_file() as u8, entry.path_is_symlink() as u8]);
            if entry.path_is_symlink() {
                field(
                    hash,
                    fs::read_link(entry.path())?.as_os_str().as_encoded_bytes(),
                );
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                hash.update(meta.permissions().mode().to_le_bytes());
            }
            if meta.is_file() {
                let mut f = fs::File::open(entry.path())?;
                hash.update(meta.len().to_le_bytes());
                ensure!(
                    io::copy(&mut f, hash)? == meta.len(),
                    "{} changed during hashing",
                    entry.path().display()
                );
            }
        }
        field(hash, b"");
    }
    Ok(())
}

type Hash = [u8; 32];

#[derive(serde::Serialize, serde::Deserialize, PartialEq)]
pub(super) struct Key {
    settings: Hash,
    sources: Hash,
    dependencies: Hash,
}

pub(super) fn key(
    config: &Project,
    rule: &Rule,
    inputs: &[PathBuf],
    deps: &[Product],
) -> Result<Result<Key, &'static str>> {
    let inferred = !rule.outputs.is_empty() && (!inputs.is_empty() || !deps.is_empty());
    if rule.is_service() {
        return Ok(Err("service must start"));
    }
    if rule.cache == Some(false) {
        return Ok(Err("cache disabled"));
    }
    if rule.has_action() && !rule.cache.unwrap_or(inferred) {
        return Ok(Err(if rule.outputs.is_empty() {
            "no outputs declared"
        } else {
            "no inputs declared"
        }));
    }
    let mut dependencies = Sha256::new();
    for dep in deps {
        let Some(stamp) = dep.stamp else {
            return Ok(Err("uncached dependency"));
        };
        dependencies.update(stamp);
    }
    let mut hash = Sha256::new();
    field(&mut hash, env!("CARGO_PKG_VERSION").as_bytes());
    field(&mut hash, config.root.as_os_str().as_encoded_bytes());
    field(
        &mut hash,
        &serde_json::to_vec(&(
            &rule.action,
            &rule.command,
            &rule.outputs,
            &rule.deps,
            &config.env,
            &rule.env_inputs,
        ))?,
    );
    for name in &rule.env_inputs {
        let value = config
            .env
            .get(name)
            .map(std::ffi::OsString::from)
            .or_else(|| std::env::var_os(name));
        hash.update([value.is_some() as u8]);
        if let Some(v) = value {
            field(&mut hash, v.as_encoded_bytes());
        }
    }
    let mut sources = Sha256::new();
    files(&mut sources, inputs)?;
    Ok(Ok(Key {
        settings: hash.finalize().into(),
        sources: sources.finalize().into(),
        dependencies: dependencies.finalize().into(),
    }))
}

pub(super) fn digest(value: impl serde::Serialize) -> Result<Hash> {
    Ok(Sha256::digest(serde_json::to_vec(&value)?).into())
}

fn output(path: &Path) -> Result<Option<Hash>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut hash = Sha256::new();
    if meta.is_symlink() {
        hash.update(b"link");
        field(
            &mut hash,
            fs::read_link(path)?.as_os_str().as_encoded_bytes(),
        );
    } else {
        hash.update(b"tree");
        files(&mut hash, &[path.to_owned()])?;
    }
    Ok(Some(hash.finalize().into()))
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
pub(super) struct Record {
    key: Option<Key>,
    outputs: std::collections::BTreeMap<PathBuf, Hash>,
    owned: std::collections::BTreeSet<PathBuf>,
    source: Option<PathBuf>,
}

impl Record {
    pub(super) fn read(path: &Path) -> Option<Self> {
        serde_json::from_slice(&fs::read(path).ok()?).ok()
    }
    pub(super) fn reusable(&self, key: &Key) -> Result<Result<Hash, String>> {
        let Some(old) = &self.key else {
            return Ok(Err("previous build was uncached".into()));
        };
        if old.settings != key.settings {
            return Ok(Err("command, outputs or environment changed".into()));
        }
        if old.sources != key.sources {
            return Ok(Err("inputs changed".into()));
        }
        if old.dependencies != key.dependencies {
            return Ok(Err("dependency changed".into()));
        }
        for (path, hash) in &self.outputs {
            let Some(current) = output(path)? else {
                return Ok(Err(format!("missing output {}", path.display())));
            };
            if current != *hash {
                return Ok(Err(format!("output changed: {}", path.display())));
            }
        }
        Ok(Ok(digest((key, &self.outputs))?))
    }

    pub(super) fn prepare(previous: Option<&Self>, rule: &Rule, key: Option<Key>) -> Result<Self> {
        let mut owned = std::collections::BTreeSet::new();
        for path in &rule.outputs {
            let exists = match fs::symlink_metadata(path) {
                Ok(_) => true,
                Err(e) if e.kind() == io::ErrorKind::NotFound => false,
                Err(e) => return Err(e.into()),
            };
            // A rebuild must not silently adopt edits to a generated directory.
            let ours = exists
                && previous.is_some_and(|old| old.owned.contains(path))
                && previous.and_then(|old| old.outputs.get(path)) == output(path)?.as_ref();
            if exists && rule.action.is_some() {
                ensure!(
                    ours,
                    "refusing to replace existing or modified {}",
                    path.display()
                );
            }
            if !exists || ours {
                owned.insert(path.clone());
            }
        }
        Ok(Self {
            key,
            owned,
            source: if rule.generated {
                rule.inputs.first().cloned()
            } else {
                None
            },
            ..Default::default()
        })
    }

    pub(super) fn finish(mut self, path: &Path, rule: &Rule) -> Result<Option<Hash>> {
        if self.key.is_none() && self.owned.is_empty() {
            return Ok(None);
        }
        for file in &rule.outputs {
            if self.key.is_some() || self.owned.contains(file) {
                self.outputs
                    .insert(file.clone(), output(file)?.context("output disappeared")?);
            }
        }
        let result = self
            .key
            .as_ref()
            .map(|k| digest((k, &self.outputs)))
            .transpose()?;
        fs::create_dir_all(path.parent().unwrap())?;
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        let mut f = fs::File::create_new(&tmp)?;
        let saved = serde_json::to_writer(&mut f, &self)
            .map_err(anyhow::Error::from)
            .and_then(|_| Ok(fs::rename(&tmp, path)?));
        if saved.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        saved?;
        Ok(result)
    }
}

// Refuse traversal through an intermediate link, including links pointing
// back inside the project. A final link is removed without touching its target.
fn safe_path(path: &Path) -> bool {
    use std::path::Component;
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|c| matches!(c,Component::Normal(s) if s!=".git") || c == Component::CurDir)
        && path.file_name().is_some()
        && !path.ancestors().skip(1).any(Path::is_symlink)
}

pub(crate) fn previous_sources(dir: &Path, name: &str) -> Result<Vec<(String, PathBuf)>> {
    let state = dir.join(".rules");
    if !state.try_exists()? {
        return Ok(Vec::new());
    }
    let prefix = format!("{name}__");
    let mut sources = Vec::new();
    for entry in fs::read_dir(&state)? {
        let entry = entry?;
        let filename = entry.file_name();
        if let Some(id) = filename.to_str().and_then(|s| s.strip_suffix(".stamp"))
            && id.starts_with(&prefix)
            && entry.file_type()?.is_file()
            && let Some(source) = Record::read(&entry.path()).and_then(|r| r.source)
        {
            sources.push((id.to_string(), source));
        }
    }
    sources.sort();
    Ok(sources)
}

pub(crate) fn clean(config: &Project, dir: &Path, names: &[&str], list: bool) -> Result<()> {
    let state = dir.join(".rules");
    ensure!(
        !state.is_symlink(),
        "refusing a symlinked rule state directory"
    );
    for &name in names.iter().rev() {
        let path = state.join(format!("{name}.stamp"));
        if !path.try_exists()? {
            continue;
        }
        let rule = &config.rules[name];
        if let Some(record) = Record::read(&path) {
            for file in &rule.outputs {
                if !record.owned.contains(file) {
                    continue;
                }
                if !safe_path(file)
                    || !record.outputs.contains_key(file)
                    || record.outputs.get(file) != output(file)?.as_ref()
                {
                    eprintln!(
                        "[testrunner] keeping missing, modified or unsafe output {}",
                        file.display()
                    );
                    continue;
                }
                let meta = fs::symlink_metadata(file)?;
                println!("{}", file.display());
                if !list {
                    if meta.is_dir() {
                        fs::remove_dir_all(file)?;
                    } else {
                        fs::remove_file(file)?;
                    }
                }
            }
        }
        println!("{}", path.display());
        if !list {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}
