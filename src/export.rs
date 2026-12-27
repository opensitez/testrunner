//! Stand-alone report comparison and JUnit XML export.
use crate::model::{TestExecution, TestReport, TestResult};
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeMap,
    fs,
    io::{BufWriter, Write},
    path::Path,
};

fn id(report: &TestReport, case: &TestExecution) -> String {
    // Original generic reports stored the executable basename in "language".
    // Vybe dropped file extensions in its display names, so use the full path there.
    let generic = report.protocol.as_deref().map_or_else(
        || {
            report
                .runtime
                .split_whitespace()
                .next()
                .and_then(|s| Path::new(s).file_name())
                .is_some_and(|name| name == case.language.as_str())
        },
        |p| p != "vybe",
    );
    if !generic {
        return case.path.to_string_lossy().into_owned();
    }
    if case.category == "." {
        case.name.clone()
    } else {
        format!("{}/{}", case.category, case.name)
    }
}

fn index(report: &TestReport) -> Result<BTreeMap<String, TestResult>> {
    let mut cases = BTreeMap::new();
    for c in &report.executions {
        let key = id(report, c);
        ensure!(
            cases.insert(key.clone(), c.result).is_none(),
            "ambiguous case ID {key:?}"
        );
    }
    Ok(cases)
}

pub fn compare(args: &[String]) -> Result<()> {
    let paths: Vec<_> = args.iter().filter(|s| *s != "--json").collect();
    ensure!(
        paths.len() == 2 && args.len() <= 3 && paths.iter().all(|p| !p.starts_with('-')),
        "use compare BEFORE.json AFTER.json [--json]"
    );
    let load =
        |s: &String| crate::report::load(Path::new(s)).with_context(|| format!("loading {s}"));
    let (a, b) = (load(paths[0])?, load(paths[1])?);
    let (before, after) = (index(&a)?, index(&b)?);
    let mut added = vec![];
    let mut removed = vec![];
    let mut fixes = vec![];
    let mut regressions = vec![];
    let mut other = vec![];
    let mut old_pass = 0;
    let mut new_pass = 0;
    use TestResult::*;
    for (key, &old) in &before {
        let Some(&new) = after.get(key) else {
            removed.push(key);
            continue;
        };
        old_pass += usize::from(old == Pass);
        new_pass += usize::from(new == Pass);
        match (old, new) {
            (Pass, Fail | Error | Timeout) => regressions.push(key),
            (Fail | Error | Timeout, Pass) => fixes.push(key),
            _ if old != new => other.push((key, old, new)),
            _ => {}
        }
    }
    added.extend(after.keys().filter(|k| !before.contains_key(*k)));
    let shared = before.len() - removed.len();
    if args.iter().any(|s| s == "--json") {
        println!(
            "{}",
            serde_json::json!({"before":a.runtime,"after":b.runtime,"shared":shared,
            "passed_before":old_pass,"passed_after":new_pass,"added":added,"removed":removed,
            "fixes":fixes,"regressions":regressions,"other_changes":other})
        );
    } else {
        println!(
            "{} → {}\n{shared} shared cases, passes on shared cases: {old_pass} → {new_pass}",
            a.runtime, b.runtime
        );
        for (label, list) in [
            ("Regressions", regressions),
            ("Newly passing", fixes),
            ("Added", added),
            ("Removed", removed),
        ] {
            println!("{label} ({})", list.len());
            for name in list {
                println!("  {name}");
            }
        }
        println!("Other changes ({})", other.len());
        for (key, a, b) in other {
            println!("  {key}  {a:?} → {b:?}");
        }
    }
    Ok(())
}

fn xml(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\n' => out.push_str("&#10;"),
            '\r' => out.push_str("&#13;"),
            '\t' => out.push_str("&#9;"),
            '\0'..='\u{1f}' | '\u{fffe}' | '\u{ffff}' => out.push('\u{fffd}'),
            _ => out.push(ch),
        }
    }
    out
}
pub fn junit(report: &TestReport, path: &Path, seconds: f64) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut out = BufWriter::new(fs::File::create(path)?);
    writeln!(out, r#"<?xml version="1.0" encoding="UTF-8"?>"#)?;
    writeln!(
        out,
        r#"<testsuite name="testrunner" tests="{}" failures="{}" errors="{}" skipped="{}" time="{seconds:.3}">"#,
        report.total, report.failed, report.errors, report.skipped
    )?;
    for c in &report.executions {
        writeln!(
            out,
            r#"  <testcase classname="{}" name="{}" time="{:.3}">"#,
            xml(&c.category),
            xml(&id(report, c)),
            c.duration_ms as f64 / 1000.
        )?;
        use TestResult::*;
        match c.result {
            Pass => {}
            Skip => writeln!(out, "    <skipped/>")?,
            Fail | Timeout | Error => {
                let tag = if c.result == Error {
                    "error"
                } else {
                    "failure"
                };
                writeln!(
                    out,
                    r#"    <{tag} type="{:?}">{}</{tag}>"#,
                    c.result,
                    xml(&c.message)
                )?;
            }
        }
        writeln!(out, "  </testcase>")?;
    }
    writeln!(out, "</testsuite>")?;
    out.flush()?;
    Ok(())
}
