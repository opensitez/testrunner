//! Project-configured test runner.
//! Drivers run as external processes selected by the project configuration.

mod adapter;
mod bazel_proto;
mod bench;
mod cli;
mod concurrency;
mod export;
mod inventory;
mod model;
mod output;
mod params;
mod pool;
mod profiles;
mod project;
mod report;
mod reporter;
mod reporting;
mod result_adapter;
mod rules;
mod run;
mod safety;
mod schedule;
mod services;
mod style;
mod suites;
mod tap;

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

const HELP: &str = "\
testrunner — run a project's tests with its configured driver

Usage:
  testrunner init [--protocol NAME] [--tests DIR] [-- PROGRAM ARG...]
  testrunner build <rules...> [-j N] [--rule-jobs N] [--explain] [--rebuild] [--list] [--profile NAME]
  testrunner clean [rules...] [--list] [--profile NAME]
  testrunner plan <targets...> [options]
  testrunner run <targets...> [options]
  testrunner bench <targets...> [--repeat N] [--json]
  testrunner compare BEFORE.json AFTER.json [--json]
  testrunner summary <suite-or-path>... [options]
  testrunner dashboard [--sort COL] [--desc] [--watch] [options]

Project options:
  --config FILE       use this file instead of the nearest testrunner.json
  --profile NAME      select a named execution profile
  --results DIR       override the report directory

Selection for plan, run and bench:
  --write-manifest FILE  save selected paths to a new file
  --manifest FILE        use a frozen list instead of targets
  --rerun REPORT         replay the cases in a JSON report instead of targets
  --failed               only failures, timeouts and errors from --rerun or the latest report
  --shard INDEX/TOTAL    take one disjoint shard of the sorted list, starting at 1

Run options:
  --tap FILE          stream TAP 13 results to a file or - for stdout
  --result-format FMT read command verdicts from exit codes or TAP (exit, tap)
  --junit FILE        write a JUnit XML report
  --rule-jobs N       maximum parallel prerequisites (defaults to -j)
  --explain           show why a rule runs or is reused
  --rebuild           ignore cached rule results for build, run or bench
  --list              print discovered tests without running them
  --runtime CMD       override the driver or run without a config
  --worker-concurrency N  requests per persistent process (1..64, default 1)
  --protocol NAME     choose command, bazel or ready for --runtime
  --ext LIST          filter directory scans by extension, e.g. js,mjs
  --tests DIR         override the test root
  --cold              start a fresh process for each case
  -j N                set the number of workers
  --suites N          limit active suites (default 3)
  --memory-limit-mb N set the per-worker memory budget (0 disables)
  --timeout SECS      set the per-case deadline
  --progress          show a live table by suite
  --json              write a JSON report and compare with the previous run
  --save              save logs for summary and dashboard
  --durable-journal   sync each start before dispatch
  --verbose           stream failures as they happen

Only use trusted projects. Discovery can run commands from the config.";

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = args.first().map(String::as_str);
    if matches!(command, Some("-V" | "--version")) {
        println!("testrunner {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if matches!(command, Some("help" | "-h" | "--help"))
        || (matches!(
            command,
            Some(
                "build"
                    | "clean"
                    | "run"
                    | "summary"
                    | "dashboard"
                    | "init"
                    | "compare"
                    | "plan"
                    | "bench"
            )
        ) && matches!(args.get(1).map(String::as_str), Some("-h" | "--help")))
    {
        println!("{HELP}");
        return Ok(());
    }
    if let Some(cmd @ ("build" | "clean" | "run" | "plan" | "bench" | "summary" | "dashboard")) =
        command
    {
        cli::validate(cmd, &args[1..])?;
    }
    match command {
        Some(cmd @ ("run" | "plan" | "bench")) => cmd_run(cmd, &args[1..]),
        Some("clean") => rules::clean(&args[1..]),
        Some("build") => rules::build(&args[1..]),
        Some("init") => cli::init(&args[1..]),
        Some("compare") => export::compare(&args[1..]),
        Some("summary") => cmd_summary(&args[1..]),
        Some("dashboard") => cmd_dashboard(&args[1..]),
        _ => {
            eprintln!("{HELP}");
            std::process::exit(2)
        }
    }
}

fn flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

fn positionals(args: &[String]) -> Vec<&String> {
    let mut out = Vec::new();
    let mut skip_next = false;
    for arg in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if arg.starts_with("--") || arg == "-j" {
            skip_next = !matches!(
                arg.as_str(),
                "--verbose"
                    | "--cold"
                    | "--progress"
                    | "--json"
                    | "--save"
                    | "--durable-journal"
                    | "--list"
                    | "--rebuild"
                    | "--explain"
                    | "--failed"
            );
            continue;
        }
        out.push(arg);
    }
    out
}

/// `testrunner dashboard` — one row per language across every saved log.
///
/// The `count_results.sh` equivalent for `run --save` output, with three
/// differences that matter:
///
/// * It counts VERDICTS, not lines containing "FAIL". A grep also matches the
///   `failures:` block, the `---- slug ----` headers and any harness
///   `FAIL: want [...]` the program printed, so the same run reads worse than
///   it is.
/// * It groups by the LANGUAGE in each slug, not the filename. Three saved
///   php logs are one `php` row; `${base%%.*}` would have labelled all three
///   `tests`.
/// * `TIMEOUT` is a verdict now, so timeouts are counted rather than inferred
///   from a "has been running" line that no longer exists.
fn cmd_dashboard(args: &[String]) -> Result<()> {
    // `watch testrunner dashboard` loses the colour, because `watch` is not a
    // terminal and `style` correctly refuses to paint a pipe. `--watch` redraws
    // from inside the process instead, where stdout IS the terminal.
    let project = project::Project::load(args)?;
    let results_dir = project.results_dir(args);
    if !args.iter().any(|a| a == "--watch") {
        return render_dashboard(args, &results_dir, &project);
    }
    let secs: u64 = flag(args, "--interval")
        .and_then(|v| v.parse().ok())
        .unwrap_or(2);
    loop {
        // Home + erase-below, not erase-all: the screen is overwritten in place
        // so a redraw does not flash.
        print!("\x1b[H\x1b[J");
        render_dashboard(args, &results_dir, &project)?;
        println!(
            "\n{}",
            style::grey(&format!("refreshing every {secs}s — ^C to stop"))
        );
        use std::io::Write;
        let _ = std::io::stdout().flush();
        std::thread::sleep(std::time::Duration::from_secs(secs));
    }
}

fn render_dashboard(args: &[String], results_dir: &Path, project: &project::Project) -> Result<()> {
    let saved_dir = results_dir.join("saved");
    let sort_by = flag(args, "--sort")
        .unwrap_or("percent")
        .to_ascii_lowercase();
    let desc = args.iter().any(|a| a == "--desc");

    #[derive(Default)]
    struct Row {
        ok: usize,
        failed: usize,
        timeout: usize,
        skipped: usize,
        /// Tests the in-flight log said it would run, when one is running.
        expected: usize,
        running: bool,
        /// The owning process is gone but the log never finished.
        interrupted: bool,
        /// Seconds since the newest of this suite's logs was written.
        age: Option<u64>,
    }
    let mut rows: std::collections::BTreeMap<String, Row> = Default::default();

    // The suites are the directories under `tests/` — the same list that gives
    // a never-run suite its row further down. When full directory suites are
    // available, read only their canonical logs.
    //
    // Reading every `.txt` in the directory counted a test once per file it
    // appeared in, and that directory accumulates files that are not the
    // suite's log: per-category runs (`tests.cobol.category_data_editing.txt`)
    // and duplicates of a whole suite (`fortran.txt` beside
    // `tests.fortran.txt`). Summed, an eight-day-old fortran log and today's
    // reported 11920 tests for a 5954-test suite at a blended 73% — neither
    // run's number — and `done` ran past 100%, because `expected` came from the
    // one log still in flight while ok/fail came from both.
    let generic = !project.directory_suites;
    let test_root = project.tests.as_deref().unwrap_or(Path::new("tests"));
    let extracted = if generic {
        project.suites.keys().cloned().collect()
    } else {
        suite_dirs(test_root)
    };
    let mut logs = std::collections::BTreeMap::new();
    if !generic {
        for suite in &extracted {
            let log = saved_log_path(results_dir, &test_root.join(suite));
            if log.is_file() {
                logs.insert(log, suite.clone());
            }
        }
    }
    // A fresh directory-based profile may contain only category runs. Display those
    // targets separately until a full suite is saved. Never sum overlaps.
    let per_target = logs.is_empty();
    if per_target {
        // A generic driver can run unrelated targets, or a whole suite and a
        // subset in different invocations. Keep each log separate.
        for entry in std::fs::read_dir(&saved_dir).into_iter().flatten() {
            let log = entry?.path();
            if log.is_file() && log.extension().is_some_and(|ext| ext == "txt") {
                let suite = project
                    .suites
                    .iter()
                    .find(|(_, suite)| saved_log_path(results_dir, suite.path()) == log)
                    .map(|(alias, _)| alias.clone())
                    .unwrap_or_else(|| log.file_stem().unwrap().to_string_lossy().into_owned());
                logs.insert(log, suite);
            }
        }
    }
    anyhow::ensure!(
        !logs.is_empty(),
        "no suite logs in {} — run `testrunner run <suite> --save` first",
        saved_dir.display()
    );

    let now = std::time::SystemTime::now();
    for (log, suite) in &logs {
        let text = std::fs::read_to_string(log)?;
        // A run in flight has written its `running N tests` header and some
        // verdicts, but not the closing `test result:` line — `--save` streams
        // and only appends the tail at the end. No lockfile needed, and two
        // testrunners writing different suites are distinguished for free.
        let finished = text.lines().any(|l| l.starts_with("test result:"));
        let announced: usize = text
            .lines()
            .find_map(|l| {
                l.strip_prefix("running ")?
                    .split_whitespace()
                    .next()?
                    .parse()
                    .ok()
            })
            .unwrap_or(0);
        // Ask the owning process, if a sidecar names one.
        let owner_pid: Option<u32> = std::fs::read_to_string(run_marker(log))
            .ok()
            .and_then(|t| t.trim().parse().ok());
        let live = owner_pid.is_some_and(pid_alive);
        let orphaned = owner_pid.is_some() && !live;
        let age = std::fs::metadata(log)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .map(|d| d.as_secs());
        // Create a row before the first verdict so queued suites stay visible.
        let row = rows.entry(suite.clone()).or_default();
        for line in text.lines() {
            let Some(rest) = line.strip_prefix("test ") else {
                continue;
            };
            let Some((_, verdict)) = rest.rsplit_once(" ... ") else {
                continue;
            };
            match verdict {
                "ok" => row.ok += 1,
                "ignored" => row.skipped += 1,
                "TIMEOUT" => row.timeout += 1,
                "FAILED" => row.failed += 1,
                _ => continue,
            }
        }
        if !finished {
            row.expected += announced;
            if live {
                row.running = true;
            } else {
                row.interrupted = true;
            }
        } else if orphaned {
            // Finished writing but the marker survived — the process died
            // between the last write and its own cleanup.
            row.interrupted = true;
        }
        row.age = match (row.age, age) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
    }

    let completed = |r: &Row| r.ok + r.failed + r.timeout + r.skipped;
    let pct = |r: &Row| -> f64 {
        let total = completed(r);
        if total == 0 {
            0.0
        } else {
            100.0 * r.ok as f64 / total as f64
        }
    };

    let mut ordered: Vec<(&String, &Row)> = rows.iter().collect();
    ordered.sort_by(|a, b| {
        let o = match sort_by.as_str() {
            "name" | "suite" => a.0.cmp(b.0),
            "ok" | "pass" => a.1.ok.cmp(&b.1.ok),
            "fail" | "failed" => a.1.failed.cmp(&b.1.failed),
            "skip" | "skipped" => a.1.skipped.cmp(&b.1.skipped),
            "timeout" => a.1.timeout.cmp(&b.1.timeout),
            "total" => completed(a.1).cmp(&completed(b.1)),
            _ => pct(a.1)
                .partial_cmp(&pct(b.1))
                .unwrap_or(std::cmp::Ordering::Equal),
        };
        if desc { o.reverse() } else { o }
    });

    // `run_lang_tests.py`'s columns and vocabulary: a state icon on the left,
    // then the suite name BOLD and tinted by state. There is no `state` column
    // — the icon and the colour already say it, and `done` says how much of the
    // suite the row is speaking for. One format string serves the header and
    // every row, so the two cannot drift apart.
    //
    // EVERY CELL IS PADDED BEFORE IT IS COLOURED, and the macro's slots are
    // bare `{}`. A width applies to a string's LENGTH, and an escape sequence
    // is ~9 bytes of it, so `{:>6}` handed an already-coloured cell pads
    // nothing — the table lines up in a pipe (colour off) and comes apart on a
    // terminal, which is the one place anybody reads it.
    macro_rules! row {
        ($icon:expr, $name:expr, $pct:expr, $ok:expr, $fail:expr, $to:expr, $skip:expr, $total:expr,
         $done:expr, $tail:expr) => {
            // Trimmed: a row with no tail would otherwise end in two spaces,
            // and trailing whitespace in a log is noise a diff will find.
            println!(
                "{}",
                format!(
                    "{} {} {} {} {} {} {} {} {}  {}",
                    $icon, $name, $pct, $ok, $fail, $to, $skip, $total, $done, $tail
                )
                .trim_end()
            )
        };
    }
    let head = |t: &str, w: usize| style::bold(&format!("{t:>w$}"));
    // A suite that was extracted but never saved still gets a row — `extracted`
    // is read at the top now, because it is also what chooses the logs.
    // The name column is as wide as the widest name it carries. A fixed 8 fit
    // every suite until `powershell` (10) — an over-long name does not truncate,
    // it pushes the rest of ITS row right, so one suite knocked every later
    // column out of line. The `.max(7)` keeps the table identical to before
    // whenever nothing is wider than the old fit.
    let name_w = rows
        .keys()
        .chain(extracted.iter())
        .map(|s| s.chars().count())
        .max()
        .unwrap_or(0)
        .max(7)
        + 1;
    // The columns through `done` are 48 wide plus the name; `updated` is free
    // text and is not ruled.
    let rule = style::grey(&"─".repeat(48 + name_w));
    row!(
        " ",
        style::bold(&format!("{:<name_w$}", "suite")),
        head("%ok", 6),
        head("ok", 6),
        head("fail", 6),
        head("t/o", 4),
        head("skip", 5),
        head("total", 7),
        head("done", 5),
        style::bold("updated")
    );
    println!("{rule}");

    let mut t_skip = 0;
    let (mut t_ok, mut t_fail, mut t_to, mut t_want) = (0usize, 0usize, 0usize, 0usize);
    let dash = |w: usize| style::grey(&format!("{:>w$}", "—"));
    // A suite whose saver exists but has produced no verdict yet has nothing to
    // rank, so it sorts below the ones that do — with the never-saved rows,
    // which look the same because they mean the same thing: no data.
    let (measured, queued): (Vec<_>, Vec<_>) = ordered.iter().partition(|(_, r)| completed(r) > 0);
    for (lang, r) in &measured {
        let total = completed(r);
        // A finished log never announced an expectation, and it does not need
        // to: what it ran IS the suite.
        let want = if r.expected > 0 { r.expected } else { total };
        // GREEN MEANS LIVE. A suite that has finished is not tinted at all —
        // `run_lang_tests.py` leaves `done` uncoloured for the same reason:
        // colour on the name answers "is this moving?", and a finished suite
        // that stayed green answered it wrongly. How it SCORED is the `%ok`
        // column's job, and it has its own scale.
        let (icon, paint): (&str, fn(&str) -> String) = if r.running {
            ("▶", style::green)
        } else if r.interrupted {
            ("✖", style::red)
        } else if r.failed + r.timeout > 0 {
            ("✗", style::yellow)
        } else {
            ("✓", style::plain)
        };
        // Score, not liveness: ≥90% green, 80–90% orange, below that grey.
        let score: fn(&str) -> String = match pct(r) {
            p if p >= 90.0 => style::green,
            p if p >= 80.0 => style::orange,
            _ => style::grey,
        };
        let done = format!(
            "{:>5}",
            format!(
                "{:.0}%",
                if want == 0 {
                    0.0
                } else {
                    100.0 * total as f64 / want as f64
                }
            )
        );
        row!(
            paint(icon),
            style::bold(&paint(&format!("{lang:<name_w$}"))),
            score(&format!("{:>6}", format!("{:.1}%", pct(r)))),
            format!("{:>6}", r.ok),
            format!("{:>6}", r.failed),
            format!("{:>4}", r.timeout),
            format!("{:>5}", r.skipped),
            format!("{total:>7}"),
            // A partial row is the one whose `done` matters, so it is the one
            // that gets the colour.
            if total == want {
                style::grey(&done)
            } else {
                paint(&done)
            },
            style::grey(&r.age.map(human_age).unwrap_or_else(|| "-".into()))
        );
        t_ok += r.ok;
        t_fail += r.failed;
        t_to += r.timeout;
        t_skip += r.skipped;
        t_want += want;
    }
    // Its saver exists and its PID is alive, but its wave has not come up yet.
    // Zeros would read as "everything failing"; dashes read as what it is.
    for (lang, _) in &queued {
        row!(
            style::grey("·"),
            style::grey(&format!("{lang:<name_w$}")),
            dash(6),
            dash(6),
            dash(6),
            dash(4),
            dash(5),
            dash(7),
            dash(5),
            style::grey("queued")
        );
    }

    // A suite that was extracted but never saved gets a ROW, not a sentence
    // trailing the table. `run_lang_tests.py` calls this state `queued` and
    // draws it grey with a `·`; here it means "no data", and a dashboard that
    // showed only what was measured would hide what was not. (`extracted` is
    // read above the header — it feeds the name column's width.)
    for lang in extracted.iter().filter(|l| !rows.contains_key(*l)) {
        row!(
            style::grey("·"),
            style::grey(&format!("{lang:<name_w$}")),
            dash(6),
            dash(6),
            dash(6),
            dash(4),
            dash(5),
            dash(7),
            dash(5),
            // No tail. The grey `·` and the dashes already say there is no
            // data; spelling it out re-invents the status column.
            ""
        );
    }

    let grand = t_ok + t_fail + t_to + t_skip;
    let overall = if grand == 0 {
        0.0
    } else {
        100.0 * t_ok as f64 / grand as f64
    };
    let live = ordered.iter().filter(|(_, r)| r.running).count();
    let stale = ordered.iter().filter(|(_, r)| r.interrupted).count();
    let bold_at = |t: String, w: usize| style::bold(&format!("{t:>w$}"));
    println!("{rule}");
    if per_target && logs.len() > 1 {
        println!("Saved targets may overlap. Percentages are per target.");
    } else {
        row!(
            " ",
            style::bold(&format!("{:<name_w$}", "TOTAL")),
            bold_at(format!("{overall:.1}%"), 6),
            bold_at(t_ok.to_string(), 6),
            bold_at(t_fail.to_string(), 6),
            bold_at(t_to.to_string(), 4),
            bold_at(t_skip.to_string(), 5),
            bold_at(grand.to_string(), 7),
            bold_at(
                format!(
                    "{:.0}%",
                    if t_want == 0 {
                        0.0
                    } else {
                        100.0 * grand as f64 / t_want as f64
                    }
                ),
                5
            ),
            ""
        );
    }
    // A status line of its own, not a cell on the TOTAL row: a suite still
    // running, or one whose process died mid-log, makes its own percentage a
    // partial population, and that is a sentence, not a column.
    if live > 0 {
        println!(
            "{}",
            style::green(&format!("▶ {live} suite(s) still running"))
        );
    }
    if stale > 0 {
        println!(
            "{}",
            style::red(&format!(
                "✖ {stale} suite(s) interrupted — rerun before trusting those rows"
            ))
        );
    }
    Ok(())
}

// ── summary ─────────────────────────────────────────────────────────────────

/// `testrunner summary php` — group a saved log's failures by category.
///
/// Reads the plain log `run --save` wrote, so it works long after the run and
/// needs nothing but the file. Parsing the verdict properly is why this is not
/// a `grep FAIL` one-liner: `FAILED` also appears in the `test result:` line,
/// and `TIMEOUT` is a separate verdict a naive grep would miss entirely.
fn cmd_summary(args: &[String]) -> Result<()> {
    let project = project::Project::load(args)?;
    let results_dir = project.results_dir(args);
    let saved_dir = results_dir.join("saved");
    let targets = positionals(args);
    anyhow::ensure!(
        !targets.is_empty(),
        "no target given (e.g. `testrunner summary php`)"
    );

    for target in targets {
        let logs = if !project.directory_suites {
            let root = project
                .tests
                .as_deref()
                .unwrap_or_else(|| Path::new("tests"));
            let path = project
                .resolve(target, root)
                .unwrap_or_else(|| target.into());
            let log = saved_log_path(&results_dir, &path);
            if log.is_file() {
                vec![log]
            } else if Path::new(target)
                .extension()
                .is_some_and(|ext| ext == "txt")
                && Path::new(target).is_file()
            {
                vec![target.into()]
            } else {
                Vec::new()
            }
        } else {
            resolve_saved(&saved_dir, target)
        };
        if logs.is_empty() {
            eprintln!(
                "[testrunner] no saved log for `{target}` in {}",
                saved_dir.display()
            );
            let mut available: Vec<String> = std::fs::read_dir(&saved_dir)
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .collect();
            available.sort();
            if available.is_empty() {
                eprintln!("  nothing saved yet. Run one:");
            } else {
                eprintln!("  available: {}", available.join(", "));
                eprintln!("  or save that target first:");
            }
            eprintln!("      testrunner run tests/{target} --save");
            std::process::exit(1);
        }
        print_saved_summary(target, &logs)?;
    }
    Ok(())
}

/// Accept whatever the user has in hand: `php`, `tests/php`, `tests.php`,
/// `php/bcmath`, or a path to the log itself.
///
/// Falling back to a PREFIX match is what makes `summary php` useful: you far
/// more often save a handful of categories than a whole suite, and an exact
/// lookup then reported "no saved log for php" with three php logs sitting in
/// the directory.
fn resolve_saved(saved_dir: &Path, target: &str) -> Vec<PathBuf> {
    let dotted = target.trim_matches('/').replace('/', ".");
    let canonical = if dotted == "tests" || dotted.starts_with("tests.") {
        dotted.clone()
    } else {
        format!("tests.{dotted}")
    };
    let legacy = dotted.strip_prefix("tests.").unwrap_or(&dotted);
    let exact = [
        PathBuf::from(target),
        saved_dir.join(format!("{canonical}.txt")),
        saved_dir.join(format!("{legacy}.txt")),
        saved_dir.join(&canonical),
        saved_dir.join(legacy),
    ];
    if let Some(hit) = exact.into_iter().find(|p| p.is_file()) {
        return vec![hit];
    }

    // `php` also matches `tests.php.arrays.txt` and `php.arrays.txt`. The
    // trailing dot keeps `php` from matching a hypothetical `phpunit.*`.
    let mut matches: Vec<PathBuf> = std::fs::read_dir(saved_dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                    n.starts_with(&format!("{dotted}."))
                        || n.starts_with(&format!("tests.{dotted}."))
                })
        })
        .collect();
    matches.sort();
    matches
}

fn print_saved_summary(target: &str, paths: &[PathBuf]) -> Result<()> {
    let mut text = String::new();
    for path in paths {
        text.push_str(
            &std::fs::read_to_string(path)
                .with_context(|| format!("reading {}", path.display()))?,
        );
        text.push('\n');
    }

    let mut by_category: std::collections::BTreeMap<String, (usize, usize)> = Default::default();
    let (mut passed, mut failed, mut timed_out, mut ignored) = (0usize, 0usize, 0usize, 0usize);

    for line in text.lines() {
        // `test <slug> ... <verdict>` and nothing else. The `test result:`
        // summary line and the `---- slug ----` headers must not be counted.
        let Some(rest) = line.strip_prefix("test ") else {
            continue;
        };
        let Some((slug, verdict)) = rest.rsplit_once(" ... ") else {
            continue;
        };
        let (fails, tos) = match verdict {
            "ok" => {
                passed += 1;
                continue;
            }
            "ignored" => {
                ignored += 1;
                continue;
            }
            "TIMEOUT" => {
                timed_out += 1;
                (0, 1)
            }
            "FAILED" => {
                failed += 1;
                (1, 0)
            }
            _ => continue,
        };
        // The slug is `lang/category/name`; group by `lang/category`, which is
        // the unit you re-run and the unit a fix lands in.
        let mut parts = slug.split('/');
        let category = match (parts.next(), parts.next(), parts.next()) {
            (Some(lang), Some(cat), Some(_)) => format!("{lang}/{cat}"),
            _ => slug.to_string(),
        };
        let entry = by_category.entry(category).or_default();
        entry.0 += fails;
        entry.1 += tos;
    }

    if let [only] = paths {
        println!("== {}", only.display());
    } else {
        // Say which logs were merged — a total over an unstated set of files
        // is not a number anyone can act on.
        println!("== {target} — {} logs merged", paths.len());
        for path in paths {
            println!("   {}", path.display());
        }
    }
    let total = passed + failed + timed_out + ignored;
    if total == 0 {
        println!("   (no test lines found — is this a `run --save` log?)");
        return Ok(());
    }

    // Worst first: where the next hour of work pays off.
    let mut rows: Vec<_> = by_category.into_iter().collect();
    rows.sort_by(|a, b| (b.1.0 + b.1.1).cmp(&(a.1.0 + a.1.1)).then(a.0.cmp(&b.0)));

    // The timeout column only appears when there are timeouts — otherwise it
    // is a column of zeroes and the output stops matching the familiar
    // `count category` shape.
    let any_timeouts = timed_out > 0;
    if any_timeouts && !rows.is_empty() {
        println!("{:>6} {:>5}  {}", "fail", "t/o", "category");
    }
    for (category, (fails, tos)) in &rows {
        if any_timeouts {
            println!("{fails:>6} {tos:>5}  {category}");
        } else {
            println!("{fails:>6}  {category}");
        }
    }

    let bad = failed + timed_out;
    println!(
        "   {passed} passed, {bad} failed ({:.1}%), {ignored} skipped of {total}{}",
        100.0 * bad as f64 / total as f64,
        if timed_out > 0 {
            format!(" — {timed_out} timed out")
        } else {
            String::new()
        },
    );
    Ok(())
}

/// Include the driver build time in saved logs.
fn provenance(driver: &std::path::Path) -> String {
    let built = std::fs::metadata(driver)
        .and_then(|m| m.modified())
        .map(|t| {
            chrono::DateTime::<chrono::Local>::from(t)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|_| "unknown".into());
    format!(
        "started {} · {} built {built}",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
        driver.display(),
    )
}

// ── run ─────────────────────────────────────────────────────────────────────

fn cmd_run(action: &str, args: &[String]) -> Result<()> {
    let mut config = project::Project::load(args)?;
    let runtime = flag(args, "--runtime").map(cli::runtime).transpose()?;
    if let Some(command) = runtime {
        let protocol = flag(args, "--protocol").unwrap_or_else(|| cli::infer_protocol(&command));
        // A runtime override may be a generic Bazel worker without our startup probe.
        config.bazel_ready = false;
        config.bazel_format = None;
        config.bazel_args = None;
        config.worker_concurrency = None;
        config.worker_cancellation = false;
        if protocol == "ready" || protocol == "bazel" {
            anyhow::ensure!(
                !command.iter().any(|arg| arg == "{file}"),
                "worker reads paths on stdin"
            );
            config.protocol = if protocol == "bazel" {
                project::Protocol::Bazel
            } else {
                project::Protocol::Ready
            };
            config.result_adapter = None;
            config.test_params = None;
        } else {
            config.protocol = project::Protocol::Command;
            config.worker_spares = 0;
        }
        config.command = command;
        config.batch_size = None;
    }
    if let Some(width) = flag(args, "--worker-concurrency") {
        config.worker_concurrency = Some(width.parse()?);
    }
    config.check_worker_width()?;
    anyhow::ensure!(
        !config.command.is_empty(),
        "no test driver configured. Specify --runtime PROGRAM (e.g. testrunner run tests --runtime python3), use --config FILE or run testrunner init"
    );
    if let Some(ext) = flag(args, "--ext") {
        anyhow::ensure!(
            config.discovery_command.is_none(),
            "--ext applies to built-in directory scans only"
        );
        config.extensions = ext
            .split(',')
            .map(|s| s.trim().trim_start_matches('.').to_owned())
            .collect();
        anyhow::ensure!(
            config.extensions.iter().all(|s| !s.is_empty()),
            "empty --ext value"
        );
    }
    if let Some(format) = flag(args, "--result-format") {
        config.result_format = if format == "tap" {
            project::ResultFormat::Tap
        } else {
            project::ResultFormat::Exit
        };
    }
    anyhow::ensure!(
        config.result_format != project::ResultFormat::Tap
            || (config.protocol == project::Protocol::Command
                && config.test_params.is_none()
                && config.result_adapter.is_none()),
        "TAP input requires command protocol without test_params or result_adapter"
    );
    let memory_mb: u64 = match flag(args, "--memory-limit-mb") {
        Some(value) => value.parse().context("invalid --memory-limit-mb")?,
        None => config.memory_limit_mb.unwrap_or(512),
    };
    safety::configure(memory_mb);
    let results_dir = config.results_dir(args);
    // Rolling suite admission is independent of the shared worker count (-j).
    let suites_at_once: usize = flag(args, "--suites")
        .and_then(|n| n.parse().ok())
        .unwrap_or(3)
        .max(1);
    let root = flag(args, "--tests")
        .map(PathBuf::from)
        .or_else(|| config.tests.clone())
        .unwrap_or_else(|| "tests".into());
    config.set_test_root(&root);
    let targets = positionals(args);
    let replay = flag(args, "--manifest").is_some()
        || flag(args, "--rerun").is_some()
        || args.iter().any(|a| a == "--failed");
    anyhow::ensure!(
        targets.is_empty() == replay,
        "supply targets or one of --manifest, --rerun or --failed"
    );
    let list = action == "plan" || args.iter().any(|arg| arg == "--list");
    if action == "bench" {
        anyhow::ensure!(
            config.protocol != project::Protocol::Command,
            "bench requires a worker or jsonl driver with process reuse"
        );
    }
    let prerequisites = rules::selected(&config, &targets)?;
    if action == "plan" {
        rules::describe(&config, &prerequisites);
    }
    let passed =
        services::with_services(&config, &results_dir, list, &prerequisites, |services| {
            run_selected(
                action,
                args,
                &config,
                services,
                &results_dir,
                &root,
                &targets,
                &prerequisites,
                suites_at_once,
            )
        })?;
    if !passed {
        std::process::exit(1);
    }
    Ok(())
}

fn run_selected(
    action: &str,
    args: &[String],
    config: &project::Project,
    services: &mut services::Services,
    results_dir: &Path,
    root: &Path,
    targets: &[&String],
    prerequisites: &[&str],
    suites_at_once: usize,
) -> Result<bool> {
    let verbose = args.iter().any(|a| a == "--verbose");
    // Warm workers are the default; `--cold` forces one fresh process per test,
    // which is the only way to prove a reset is not leaking state between them.
    let cold = args.iter().any(|a| a == "--cold");
    // Default output is cargo-test shaped — `test <slug> ... ok` per line, then
    // a failures list and a `test result:` summary. It greps, it diffs against
    // `<lang>.tests.txt`, and a tool reading it needs no terminal. `--progress`
    // swaps in the live per-suite table for a human watching a long run.
    let progress = args.iter().any(|a| a == "--progress");
    // The timestamped JSON is opt-in. Most runs are one category while
    // iterating, and writing a report per run filled `results/` with hundreds
    // of files nobody read. The run-over-run diff rides with it — without a
    // saved report there is no baseline for a later run to compare against.
    let json_report = args.iter().any(|a| a == "--json");
    // Plain-text copy of the test log, named after the target, for a stats
    // script to parse the way it parses `<lang>.tests.txt` today.
    let save = args.iter().any(|a| a == "--save");
    let durable_journal = args.iter().any(|a| a == "--durable-journal");
    // 60s, matching the point at which cargo declares a test worth mentioning.
    let timeout: u64 = flag(args, "--timeout")
        .and_then(|n| n.parse().ok())
        .or(config.timeout)
        .unwrap_or(60);
    anyhow::ensure!(timeout > 0, "--timeout must be greater than zero");
    // Account for memory budgets and warm spares without forcing all machines
    // down to two workers. Explicit concurrency remains the caller's choice.
    let threads = flag(args, "-j")
        .and_then(|n| n.parse().ok())
        .or(config.jobs)
        .unwrap_or_else(concurrency::default_jobs);
    anyhow::ensure!(threads > 0, "-j must be greater than zero");
    let under = config.command.join(" ");
    let inventory::Inventory {
        roots,
        files,
        owner,
    } = inventory::Inventory::select(config, args, targets, root, services, timeout, &under)?;
    if action == "plan" {
        let names = prerequisites
            .iter()
            .copied()
            .filter(|name| config.rules[*name].is_service())
            .chain(config.services.iter().map(|s| s.name.as_str()))
            .collect::<Vec<_>>();
        println!(
            "Config: {}",
            config.config_file.as_deref().map_or_else(
                || "none (command line)".to_owned(),
                |p| p.display().to_string()
            )
        );
        println!(
            "Profile: {}\nProject: {}\nTests: {}\nResults: {}",
            flag(args, "--profile").unwrap_or("base"),
            config.root.display(),
            root.display(),
            results_dir.display()
        );
        if config.protocol == project::Protocol::Command {
            println!("Result format: {:?}", config.result_format);
        }
        println!(
            "Driver: {under}\nProtocol: {:?}{}",
            config.protocol,
            if cold { " (cold)" } else { "" }
        );
        if config.protocol == project::Protocol::Bazel {
            println!("Bazel format: {:?}", config.bazel_format());
        }
        if config.protocol.persistent() {
            println!(
                "Concurrent requests per worker: {}",
                if cold { 1 } else { config.worker_width() }
            );
            println!(
                "Spare workers: {}",
                if cold || threads == 1 || files.len() <= threads {
                    0
                } else {
                    config.worker_spares
                }
            );
        }
        if config.protocol == project::Protocol::Jsonl {
            println!(
                "Batch size: {}",
                if cold {
                    1
                } else {
                    config.batch_size.unwrap_or(32)
                }
            );
        }
        if let Some(command) = &config.discovery_command {
            println!(
                "Discovery: {}  Timeout: {}s",
                command.join(" "),
                config.discovery_timeout.unwrap_or(timeout)
            );
        }
        println!(
            "Workers: {threads}  Active suites: {suites_at_once}  Timeout: {timeout}s  Memory limit: {} MiB per process",
            flag(args, "--memory-limit-mb")
                .and_then(|v| v.parse().ok())
                .or(config.memory_limit_mb)
                .unwrap_or(512)
        );
        println!(
            "Services: {}  Setup: {}  Teardown: {}",
            if names.is_empty() {
                "none".to_string()
            } else {
                names.join(", ")
            },
            config.setup.len(),
            config.teardown.len()
        );
        let mut counts = vec![0; roots.len()];
        for idx in owner.values() {
            counts[*idx] += 1;
        }
        for (dir, n) in roots.iter().zip(counts) {
            println!("  {n}  {}", dir.display());
        }
        println!("Total: {} cases", files.len());
        return Ok(true);
    }
    if args.iter().any(|arg| arg == "--list") {
        use std::io::{self, Write};
        let mut out = io::stdout().lock();
        for file in files {
            if let Err(error) = writeln!(out, "{}", file.display()) {
                if error.kind() == io::ErrorKind::BrokenPipe {
                    return Ok(true);
                }
                return Err(error.into());
            }
        }
        return Ok(true);
    }

    let stdout_tap = flag(args, "--tap") == Some("-");
    let mut tap = flag(args, "--tap")
        .map(|dest| tap::Writer::open(&config.caller, dest, files.len()))
        .transpose()?;
    if files.is_empty() {
        anyhow::ensure!(action != "bench", "no cases to benchmark");
        eprintln!("[testrunner] no selected cases");
        if let Some(path) = flag(args, "--junit") {
            export::junit(
                &model::TestReport::new(under),
                &config.caller.join(path),
                0.,
            )?;
        }
        return Ok(true);
    }
    let mut groups = vec![Vec::new(); roots.len()];
    for file in &files {
        groups[owner[file]].push(file.clone());
    }
    let dispatch = |schedule: std::sync::Arc<schedule::Schedule>,
                    cold: bool,
                    note: &(dyn Fn(&model::TestExecution) + Sync),
                    announce: &(dyn Fn(&Path, u64) + Sync),
                    start: &(dyn Fn(&Path, u32) + Sync)| {
        adapter::run(
            config, schedule, threads, timeout, cold, note, announce, start,
        )
    };
    if action == "bench" {
        let repeat = flag(args, "--repeat").map_or(3, |s| s.parse().unwrap());
        return bench::run(
            repeat,
            json_report,
            files.len(),
            &under,
            threads,
            config.worker_width(),
            |cold, note| {
                let tasks =
                    std::sync::Arc::new(schedule::Schedule::new(groups.clone(), suites_at_once));
                services.supervise(Some(&tasks), || {
                    Ok(dispatch(tasks.clone(), cold, note, &|_, _| {}, &|_, _| {}))
                })
            },
        );
    }
    let schedule = std::sync::Arc::new(schedule::Schedule::new(groups, suites_at_once));
    if config.worker_width() > 1 && !cold {
        eprintln!(
            "[testrunner] {} requests per process · up to {} simultaneous cases",
            config.worker_width(),
            threads
                .saturating_mul(config.worker_width())
                .min(files.len())
        );
    }
    eprintln!(
        "[testrunner] {} test(s){} · {threads} {} workers · {timeout}s timeout · under `{under}`",
        files.len(),
        if roots.len() > 1 {
            format!(" · {} suite(s), {suites_at_once} at a time", roots.len())
        } else {
            String::new()
        },
        if cold || config.protocol == project::Protocol::Command {
            "cold"
        } else if config.protocol == project::Protocol::Jsonl {
            "batch"
        } else {
            "warm"
        },
    );

    let mut counts: Vec<_> = roots
        .iter()
        .map(|root| (root.display().to_string(), 0usize))
        .collect();
    for file in &files {
        counts[owner[file]].1 += 1;
    }
    // The live table and the cargo-style per-test lines cannot share a stream:
    // the table redraws in place. Exactly one of them is on.
    let table = suites::Table::new(&counts, progress);
    let provenance = provenance(Path::new(&config.command[0]));
    if !progress && !stdout_tap {
        println!("\nrunning {} tests", files.len());
        println!("{provenance}");
    }

    let started = std::time::Instant::now();
    let mut output = reporting::State::new(reporting::Config {
        roots: &roots,
        owner: &owner,
        results_dir,
        under: &under,
        provenance: &provenance,
        started,
        table: &table,
        progress: progress || stdout_tap,
        verbose,
        save,
    })?;
    let execution_result = services.supervise(Some(&schedule), || {
        std::thread::scope(|scope| -> Result<Vec<model::TestExecution>> {
            let writer =
                reporter::Reporter::spawn(scope, reporter::DEFAULT_CAPACITY, move |event| {
                    if let (Some(tap), reporting::Event::Finished { execution, .. }) =
                        (&mut tap, &event)
                    {
                        tap.case(execution)
                            .map_err(|err| format!("writing TAP: {err}"))?;
                    }
                    output.handle(event)
                })?;
            let start = |file: &Path, pid: u32| {
                if writer.failed() {
                    schedule.cancel();
                    return;
                }
                let (ack, receiver) = if durable_journal && save {
                    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
                    (Some(sender), Some(receiver))
                } else {
                    (None, None)
                };
                if writer
                    .send(reporting::Event::Start {
                        path: file.to_owned(),
                        pid,
                        at: std::time::Instant::now(),
                        durable: ack,
                    })
                    .is_err()
                {
                    schedule.cancel();
                    return;
                }
                if let Some(receiver) = receiver {
                    if !matches!(receiver.recv(), Ok(Ok(()))) {
                        schedule.cancel();
                    }
                }
            };
            let announce = |file: &Path, seconds: u64| {
                if writer
                    .send(reporting::Event::Slow {
                        path: file.to_owned(),
                        seconds,
                    })
                    .is_err()
                {
                    schedule.cancel();
                }
            };
            let note = |execution: &model::TestExecution| {
                if writer
                    .send(reporting::Event::Finished {
                        execution: execution.clone(),
                        at: std::time::Instant::now(),
                    })
                    .is_err()
                {
                    schedule.cancel();
                }
            };
            let executions = dispatch(schedule.clone(), cold, &note, &announce, &start);
            writer.finish_with(reporting::Event::FinishRun)?;
            anyhow::ensure!(
                !schedule.is_cancelled()
                    && schedule.is_complete()
                    && executions.len() == files.len(),
                "run incomplete: {} of {} tests finished",
                executions.len(),
                files.len()
            );
            Ok(executions)
        })
    });
    table.finish();
    let executions = execution_result?;

    let mut report = model::TestReport::new(under.clone());
    report.protocol = Some(format!("{:?}", config.protocol).to_ascii_lowercase());
    if config.protocol.persistent() {
        report.worker_concurrency = Some(if cold { 1 } else { config.worker_width() });
    }
    for exec in executions {
        report.add_execution(exec);
    }
    report.duration_secs = started.elapsed().as_secs();

    let secs = started.elapsed().as_secs_f64();
    if let Some(path) = flag(args, "--junit") {
        export::junit(&report, &config.caller.join(path), secs)?;
    }
    if progress {
        report::print_console(&report);
    } else if !stdout_tap {
        for line in report::cargo_tail(&report, secs, true) {
            println!("{line}");
        }
    }
    if !stdout_tap {
        report::print_summary_table(&report, &table.summaries());
    }

    // Timestamped JSON, and the run-over-run diff that rides on it. Opt-in:
    // one report per run buried `results/` in files nobody opened.
    let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S_%9f");
    let out = results_dir.join(format!("run_{stamp}.json"));
    let previous = json_report
        .then(|| report::latest_previous(results_dir, &report.runtime, &out))
        .flatten();
    if json_report {
        report::save_json(&report, &out)?;
    }

    if progress {
        if let Some((prev_path, prev)) = &previous {
            report::compare(prev, &report).print();
            eprintln!("[testrunner] previous: {}", prev_path.display());
        }
        if json_report {
            println!("Report: {}", out.display());
        }
        println!(
            "{}/{} passed ({:.1}%) in {:.1}s — {:.0}/s across {threads} workers",
            report.passed,
            report.total,
            report.pass_rate(),
            started.elapsed().as_secs_f64(),
            report.total as f64 / started.elapsed().as_secs_f64().max(0.001),
        );
    } else {
        // cargo-style already ended with `test result:`. Keep the extras on
        // stderr so stdout stays exactly the greppable test log.
        if let Some((_, prev)) = &previous {
            let diff = report::compare(prev, &report);
            if !diff.regressions.is_empty() || !diff.fixes.is_empty() {
                eprintln!(
                    "[testrunner] vs previous: {} regression(s), {} newly passing",
                    diff.regressions.len(),
                    diff.fixes.len()
                );
            }
        }
        if report.timeouts > 0 {
            // cargo's summary line has no timeout field, so it goes to stderr
            // rather than being wedged into a format tools parse. They are
            // still counted in `failed` there, or the numbers would not add up
            // to the total.
            eprintln!(
                "[testrunner] {} test(s) timed out (counted in failed above)",
                report.timeouts
            );
        }
        if json_report {
            eprintln!("[testrunner] report: {}", out.display());
        }
    }

    Ok(report.failed == 0 && report.errors == 0)
}

/// `tests/php` → `results/testrunner/saved/tests.php.txt`.
///
/// The target with `/` turned into `.`, which is the shape the existing
/// `<lang>.tests.txt` stats scripts already read. **One file per target** —
/// `run tests/go tests/js --save` writes `tests.go.txt` and `tests.js.txt`,
/// not one merged log, because each is compared against its own suite.
/// The log for a suite, named after the RESOLVED suite path rather than the
/// spelling the caller typed.
///
/// `run go` and `run tests/go` are the same suite. Naming the log after the
/// argument gave them `go.txt` and `tests.go.txt` — two complete logs of the
/// same tests. Nothing downstream could tell them apart, because the dashboard
/// groups rows by the LANGUAGE in each slug (deliberately, so
/// `run tests/go/a tests/go/b` sums to one row). So the duplicate did not read
/// as a duplicate: it doubled ok/fail/total for that suite, and when one of the
/// pair was unfinished its announcement became the denominator for BOTH —
/// `done` at 191%.
fn saved_log_path(results_dir: &Path, resolved: &Path) -> PathBuf {
    // Relative to the working directory when possible, so an absolute target
    // does not spell its whole path into the filename.
    let rel = std::env::current_dir()
        .ok()
        .and_then(|cwd| resolved.strip_prefix(cwd).ok().map(Path::to_path_buf))
        .unwrap_or_else(|| resolved.to_path_buf());
    let name = rel.to_string_lossy().trim_matches('/').replace('/', ".");
    let name = if name.is_empty() {
        "run".to_string()
    } else {
        name
    };
    results_dir.join("saved").join(format!("{name}.txt"))
}

/// The suites ARE the directories under `tests/` — nothing is derived, listed
/// or extracted. One list says which suites exist, so a suite with no log yet
/// still gets a row and a log can be looked up by name rather than globbed.
///
/// Named `extracted_suites` until the extractor was deleted; the name implied a
/// build step that never existed here.
fn suite_dirs(test_root: &Path) -> std::collections::BTreeSet<String> {
    std::fs::read_dir(test_root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| !name.starts_with('.'))
        .collect()
}

/// `12s` / `4m` / `2h` — a raw second count is unreadable in a `watch` pane.
/// `tests.php.txt` → `.tests.php.txt.run`, the sidecar holding the owning PID.
fn run_marker(log: &Path) -> PathBuf {
    let name = log
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    log.with_file_name(format!(".{name}.run"))
}

/// Is that process still alive? `kill -0` is the portable unix probe: it sends
/// no signal and only reports whether the process exists.
fn pid_alive(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn human_age(secs: u64) -> String {
    match secs {
        0..=99 => format!("{secs}s ago"),
        100..=5399 => format!("{}m ago", secs / 60),
        _ => format!("{}h ago", secs / 3600),
    }
}
