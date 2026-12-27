//! Resolve host settings after profiles and flatten per-file jobs into the
//! ordinary graph. Generated nodes share scheduling, validation and caching.
use super::*;
use serde_json::Value;
use sha2::{Digest, Sha256};

pub(crate) fn select(rules: &mut Value, os: &str, arch: &str) -> Result<()> {
    let combined = format!("{os}-{arch}");
    for (name, rule) in rules.as_object_mut().context("rules must be an object")? {
        let fields = rule
            .as_object_mut()
            .with_context(|| format!("rule {name} must be an object"))?;
        let Some(options) = fields.remove("select") else {
            continue;
        };
        let options = options.as_object().context("select must be an object")?;
        for branch in options.values() {
            ensure!(
                branch.is_object() && branch.get("select").is_none(),
                "rule {name} expects objects without nested select"
            );
        }
        let selected = [combined.as_str(), os, arch, "default"]
            .into_iter()
            .find_map(|k| options.get(k))
            .with_context(|| format!("rule {name} has no selection for {combined} or default"))?;
        for (key, value) in selected.as_object().unwrap() {
            if value.is_null() {
                fields.remove(key);
            } else {
                fields.insert(key.clone(), value.clone());
            }
        }
    }
    Ok(())
}

pub(crate) fn sources(rule: &Rule, allow_empty: bool) -> Result<Vec<PathBuf>> {
    let mut files = rule.inputs.clone();
    for pattern in &rule.srcs {
        let start = files.len();
        let options = glob::MatchOptions {
            require_literal_separator: true,
            ..Default::default()
        };
        for entry in glob::glob_with(pattern, options)? {
            let path = entry?;
            if path.is_file() {
                files.push(path);
            }
        }
        ensure!(
            allow_empty || files.len() > start,
            "no files match {pattern:?}"
        );
    }
    let mut seen = BTreeSet::new();
    files.retain(|p| seen.insert(p.clone()));
    Ok(files)
}

fn substitute(template: &Path, source: &Path) -> Result<PathBuf> {
    let text = template
        .to_str()
        .context("expected UTF-8 output template")?;
    let stem = source
        .file_stem()
        .and_then(|s| s.to_str())
        .context("expected a file stem")?;
    let file = source
        .file_name()
        .and_then(|s| s.to_str())
        .context("expected a file name")?;
    let mut out = String::new();
    // Scan once so names containing braces cannot introduce placeholders.
    let mut tail = text;
    while let Some((prefix, rest)) = tail.split_once('{') {
        out.push_str(prefix);
        let (token, suffix) = rest.split_once('}').context("unterminated output token")?;
        out.push_str(match token {
            "stem" => stem,
            "name" => file,
            "input" => source.to_str().context("non-UTF-8 input")?,
            _ => anyhow::bail!("unknown foreach output token {{{token}}}"),
        });
        tail = suffix;
    }
    out.push_str(tail);
    Ok(out.into())
}

fn job_name(name: &str, path: &Path) -> String {
    let digest = format!("{:x}", Sha256::digest(path.as_os_str().as_encoded_bytes()));
    format!("{name}__{}", &digest[..16])
}

pub(crate) fn foreach(config: &mut Project, cleaning: Option<&Path>) -> Result<()> {
    let names: Vec<_> = config
        .rules
        .iter()
        .filter(|(_, r)| r.foreach)
        .map(|(n, _)| n.clone())
        .collect();
    for name in names {
        let mut rule = config.rules.remove(&name).unwrap();
        ensure!(
            rule.has_action()
                && !rule.is_service()
                && (!rule.srcs.is_empty() || !rule.inputs.is_empty()),
            "rule {name} needs a non-service action and sources for foreach"
        );
        let mut files =
            sources(&rule, cleaning.is_some()).with_context(|| format!("rule {name}"))?;
        if let Some(dir) = cleaning {
            // Include jobs whose input disappeared after the previous build.
            // Resolve their paths from the current template, never from an
            // arbitrary list of output paths stored in the cache.
            let mut known: BTreeSet<_> = files.iter().cloned().collect();
            for (id, path) in crate::services::cache::previous_sources(dir, &name)? {
                if job_name(&name, &path) == id && known.insert(path.clone()) {
                    files.push(path);
                }
            }
        }
        rule.foreach = false;
        rule.srcs.clear();
        let mut deps = Vec::new();
        for path in files {
            let id = job_name(&name, &path);
            let mut job = rule.clone();
            job.inputs = vec![path.clone()];
            job.outputs = rule
                .outputs
                .iter()
                .map(|output| substitute(output, &path))
                .collect::<Result<_>>()?;
            job.generated = true;
            ensure!(
                config.rules.insert(id.clone(), job).is_none(),
                "generated rule name conflicts with {id}"
            );
            deps.push(id);
        }
        config.rules.insert(
            name,
            Rule {
                deps,
                generated: true,
                ..Default::default()
            },
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn select_uses_most_specific_branch_and_allows_removal() {
        let rules = serde_json::json!({"compile":{"inputs":["a"],"select":{
            "macos-aarch64":{"inputs":null,"command":["both"]},
            "macos":{"command":["os"]},"aarch64":{"command":["arch"]},
            "default":{"command":["fallback"]}
        }}});
        for (os, arch, expected) in [
            ("macos", "aarch64", "both"),
            ("macos", "x86_64", "os"),
            ("linux", "aarch64", "arch"),
            ("windows", "x86_64", "fallback"),
        ] {
            let mut current = rules.clone();
            select(&mut current, os, arch).unwrap();
            assert_eq!(current["compile"]["command"][0], expected);
            assert_eq!(
                current["compile"].get("inputs").is_none(),
                expected == "both"
            );
        }
    }
}
