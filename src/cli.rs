//! Validate the whole command line before running project hooks or discovery.
use anyhow::{Context, Result, bail, ensure};
use std::{collections::HashSet, fs::OpenOptions, io::Write};

pub fn validate(command: &str, args: &[String]) -> Result<()> {
    let execution = matches!(command, "run" | "plan" | "bench");
    ensure!(
        !args.iter().any(|s| s == "--protocol") || args.iter().any(|s| s == "--runtime"),
        "--protocol requires --runtime"
    );
    let mut seen = HashSet::new();
    let mut it = args.iter();
    while let Some(key) = it.next() {
        let key = key.as_str();
        if !key.starts_with('-') {
            ensure!(command != "dashboard", "unexpected argument {key}");
            continue;
        }
        ensure!(seen.insert(key), "repeated option {key}");
        match key {
            "--config" | "--profile" | "--results" => {}
            "--sort" | "--interval" if command == "dashboard" => {}
            "--watch" | "--desc" if command == "dashboard" => continue,
            "--result-format"
            | "--ext"
            | "--tests"
            | "--protocol"
            | "--runtime"
            | "-j"
            | "--timeout"
            | "--memory-limit-mb"
            | "--suites"
            | "--manifest"
            | "--rerun"
            | "--shard"
            | "--worker-concurrency"
                if execution => {}
            "-j" if command == "build" => {}
            "--rule-jobs" if execution || command == "build" => {}
            "--explain" | "--rebuild" if matches!(command, "build" | "run" | "bench") => continue,
            "--list" if matches!(command, "build" | "clean") => continue,
            "--failed" if execution => continue,
            "--write-manifest" if execution => {}
            "--repeat" if command == "bench" => {}
            "--json" if matches!(command, "bench" | "run") => continue,
            "--cold" if matches!(command, "plan" | "run") => continue,
            "--verbose" | "--list" | "--progress" | "--save" | "--durable-journal"
                if command == "run" =>
            {
                continue;
            }
            "--tap" | "--junit" if command == "run" => {}
            _ => bail!("unknown option {key} for {command}"),
        }
        let value = it
            .next()
            .filter(|s| {
                !s.is_empty() && (!s.starts_with('-') || (key == "--tap" && s.as_str() == "-"))
            })
            .with_context(|| format!("{key} requires a value"))?;
        match key {
            "-j"
            | "--rule-jobs"
            | "--worker-concurrency"
            | "--suites"
            | "--repeat"
            | "--interval"
            | "--timeout" => {
                ensure!(
                    value.parse::<usize>().is_ok_and(|v| v > 0),
                    "{key} requires a positive integer"
                );
            }
            "--result-format" => ensure!(
                matches!(value.as_str(), "tap" | "exit"),
                "choose --result-format tap or exit"
            ),
            "--protocol" => ensure!(
                matches!(value.as_str(), "ready" | "bazel" | "command"),
                "choose --protocol bazel, ready or command"
            ),
            "--memory-limit-mb" => {
                value.parse::<u64>().context("invalid --memory-limit-mb")?;
            }
            "--shard" => {
                shard(value)?;
            }
            "--sort" => ensure!(
                matches!(
                    value.to_ascii_lowercase().as_str(),
                    "percent" | "name" | "pass" | "fail" | "skip" | "timeout" | "total"
                ),
                "invalid --sort column"
            ),
            _ => {}
        }
    }
    ensure!(
        !seen.contains("--tap") || !seen.contains("--list"),
        "cannot use --tap with --list"
    );
    ensure!(
        crate::flag(args, "--tap") != Some("-")
            || !(seen.contains("--progress") || seen.contains("--verbose")),
        "--tap - needs stdout, omit --progress and --verbose"
    );
    ensure!(
        !seen.contains("--tap") || crate::flag(args, "--tap") != crate::flag(args, "--junit"),
        "choose distinct TAP and JUnit files"
    );
    ensure!(
        !seen.contains("--list") || !seen.contains("--junit"),
        "cannot use --junit with --list"
    );
    ensure!(
        !seen.contains("--manifest") || !(seen.contains("--failed") || seen.contains("--rerun")),
        "choose a manifest or a previous report"
    );
    Ok(())
}

pub fn shard(value: &str) -> Result<(usize, usize)> {
    let (i, n) = value
        .split_once('/')
        .context("--shard expects INDEX/TOTAL")?;
    let i = i.parse().context("invalid --shard index")?;
    let n = n.parse().context("invalid --shard total")?;
    ensure!(i > 0 && i <= n, "--shard expects 1 <= INDEX <= TOTAL");
    Ok((i, n))
}

pub fn infer_protocol(command: &[String]) -> &'static str {
    if command
        .iter()
        .skip(1)
        .any(|arg| arg == "--persistent_worker")
    {
        "bazel"
    } else if command.iter().skip(1).any(|arg| arg == "--worker") {
        "ready"
    } else {
        "command"
    }
}

pub fn init(args: &[String]) -> Result<()> {
    let split = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let options = args[..split].chunks(2);
    let mut protocol = "command";
    let mut tests = "tests";
    for pair in options {
        match pair {
            [key, value] if key == "--protocol" => protocol = value,
            [key, value] if key == "--tests" && !value.is_empty() => tests = value,
            _ => bail!("use init [--protocol NAME] [--tests DIR] [-- PROGRAM ARG...]"),
        }
    }
    let mut driver = args.get(split + 1..).unwrap_or_default().to_vec();
    if !args[..split].iter().any(|s| s == "--protocol") {
        protocol = infer_protocol(&driver);
    }
    let example = split == args.len();
    if example {
        ensure!(
            protocol == "command",
            "provide a driver after -- for {protocol}"
        );
        driver = vec![
            "python3".into(),
            "-m".into(),
            "json.tool".into(),
            "{file}".into(),
        ];
    }
    ensure!(
        driver.first().is_some_and(|s| !s.is_empty()),
        "expected a driver after --"
    );
    ensure!(
        matches!(protocol, "command" | "ready" | "bazel" | "jsonl"),
        "unknown protocol {protocol}"
    );
    for token in &driver {
        if matches!(token.as_str(), "{file}" | "{files}" | "{target}") {
            ensure!(
                matches!(
                    (protocol, token.as_str()),
                    ("command", "{file}") | ("jsonl", "{files}")
                ),
                "invalid placeholder for {protocol}"
            );
        }
    }
    let mut config = serde_json::json!({"protocol":protocol, "tests":tests,
        "command":driver,"suites":{"all":tests},"jobs":4,"timeout":60});
    if example {
        config["extensions"] = serde_json::json!(["json"]);
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open("testrunner.json")
        .context("creating testrunner.json (existing files are never replaced)")?;
    writeln!(file, "{}", serde_json::to_string_pretty(&config)?)?;
    println!(
        "Created testrunner.json for {protocol}. Put {} in {tests}/ and run 'testrunner plan all'.",
        if example { "JSON files" } else { "tests" }
    );
    Ok(())
}

pub fn runtime(value: &str) -> Result<Vec<String>> {
    let argv: Vec<String> = if value.trim_start().starts_with('[') {
        serde_json::from_str(value).context("expected a JSON array of runtime arguments")?
    } else {
        value.split_whitespace().map(str::to_owned).collect()
    };
    ensure!(
        argv.first().is_some_and(|s| !s.is_empty()),
        "--runtime requires a command"
    );
    ensure!(
        !argv
            .iter()
            .any(|s| matches!(s.as_str(), "{target}" | "{files}")),
        "use {{file}} for --runtime"
    );
    Ok(argv)
}
