//! Apply one named project override before normal project validation.
use crate::project::Project;
use anyhow::{Context, Result, ensure};
use serde_json::Value;

pub fn parse(args: &[String], bytes: &[u8]) -> Result<Project> {
    let mut document: Value = serde_json::from_slice(bytes)?;
    let base = document
        .as_object_mut()
        .context("expected a project object")?;
    let profiles = base
        .remove("profiles")
        .unwrap_or_else(|| Value::Object(Default::default()));
    let profiles = profiles.as_object().context("profiles must be an object")?;
    for (name, settings) in profiles {
        ensure!(
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')),
            "invalid profile name {name:?}"
        );
        ensure!(settings.is_object(), "profile {name} must be an object");
    }
    let count = args.iter().filter(|s| *s == "--profile").count();
    ensure!(count <= 1, "select only one --profile");
    if count == 1 {
        let name = crate::flag(args, "--profile").context("--profile needs a name")?;
        let settings = profiles
            .get(name)
            .with_context(|| {
                format!(
                    "unknown profile {name:?}, available profiles [{}]",
                    profiles.keys().cloned().collect::<Vec<_>>().join(", ")
                )
            })?
            .as_object()
            .unwrap();
        for (key, value) in settings {
            if value.is_null() {
                base.remove(key);
            } else {
                base.insert(key.clone(), value.clone());
            }
        }
        // Keep saved logs and comparisons separate across execution modes.
        if !settings.get("results").is_some_and(Value::is_string) {
            let dir = match base.get("results") {
                Some(v) => v.as_str().context("results must be a directory string")?,
                None => "results/testrunner",
            };
            let dir = std::path::Path::new(dir).join(name);
            base.insert("results".into(), serde_json::to_value(dir)?);
        }
    }
    if let Some(rules) = base.get_mut("rules") {
        crate::rules::expand::select(rules, std::env::consts::OS, std::env::consts::ARCH)?;
    }
    // A rules-only project can be built independently or supplied a driver
    // on the command line. Keep rejecting half-specified driver configs.
    if base
        .get("rules")
        .and_then(Value::as_object)
        .is_some_and(|r| !r.is_empty())
        && !base.contains_key("command")
        && !base.contains_key("protocol")
    {
        base.insert("protocol".into(), Value::String("command".into()));
        base.insert("command".into(), Value::Array(vec![]));
    }
    Ok(serde_json::from_value(document)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    const PROJECT: &[u8] = br#"{
        "protocol":"jsonl","command":["default","{files}"],"jobs":3,
        "results":"reports","discovery_command":["find-cases"],
        "profiles":{
            "lint":{"protocol":"command","command":["lint","{file}"],"discovery_command":null},
            "slow":{"timeout":900,"results":"out"},
            "bad":{"timeot":1}
        }
    }"#;

    #[test]
    fn select_one_profile_before_driver_validation() {
        let default = parse(&[], PROJECT).unwrap();
        assert_eq!(default.command[0], "default");
        assert!(default.discovery_command.is_some());
        let lint = parse(&["--profile".into(), "lint".into()], PROJECT).unwrap();
        assert_eq!(lint.command[0], "lint");
        assert_eq!(lint.jobs, Some(3));
        assert!(lint.discovery_command.is_none());
        assert_eq!(
            lint.results_dir(&[]),
            std::path::Path::new("reports").join("lint")
        );
        let slow = parse(&["--profile".into(), "slow".into()], PROJECT).unwrap();
        assert_eq!(slow.timeout, Some(900));
        assert_eq!(slow.results_dir(&[]), std::path::PathBuf::from("out"));
    }

    #[test]
    fn reject_missing_unknown_duplicate_or_invalid_profile() {
        for args in [
            vec!["--profile"],
            vec!["--profile", "unknown"],
            vec!["--profile", "bad"],
            vec!["--profile", "slow", "--profile", "lint"],
        ] {
            assert!(
                parse(
                    &args.into_iter().map(String::from).collect::<Vec<_>>(),
                    PROJECT
                )
                .is_err()
            );
        }
        assert!(parse(&[], br#"{"profiles":{"../oops":{}}}"#).is_err());
    }
}
