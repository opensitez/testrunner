#![cfg(unix)]
use serde_json::{Value, json};
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
};

struct Project(PathBuf);
impl Project {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "tr-workflow-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        fs::create_dir(path.join("cases")).unwrap();
        Self(path)
    }
    fn write(&self, name: &str, content: &str) {
        fs::write(self.0.join(name), content).unwrap();
    }
    fn config(&self, settings: Value) {
        self.write("testrunner.json", &settings.to_string());
    }
    fn call(&self, args: &[&str], code: i32) -> Output {
        let out = Command::new(env!("CARGO_BIN_EXE_testrunner"))
            .args(args)
            .current_dir(&self.0)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(code), "{args:?} {out:?}");
        out
    }
    fn text(&self, args: &[&str]) -> String {
        String::from_utf8(self.call(args, 0).stdout).unwrap()
    }
    fn report(&self, path: &str) -> String {
        fs::read_dir(self.0.join(path))
            .unwrap()
            .flatten()
            .find(|e| e.file_name().to_string_lossy().starts_with("run_"))
            .unwrap()
            .path()
            .display()
            .to_string()
    }
}
impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn unconfigured_directory_and_non_destructive_init() {
    let p = Project::new();
    p.write("cases/a b.js", "exit 0");
    p.write("cases/data.txt", "exit 1");
    let out = p.call(&["run", "cases"], 1);
    assert!(String::from_utf8_lossy(&out.stderr).contains("--runtime"));
    assert!(
        p.text(&["run", "cases", "--runtime", "sh", "--ext", "js"])
            .contains("1 ok")
    );
    p.text(&["init", "--tests", "cases", "--", "sh", "{file}"]);
    let saved = fs::read(p.0.join("testrunner.json")).unwrap();
    p.call(&["init"], 1);
    assert_eq!(saved, fs::read(p.0.join("testrunner.json")).unwrap());
    assert!(
        p.text(&["plan", "all", "-j", "3", "--timeout", "4"])
            .contains("Total: 2 cases")
    );
}

#[test]
fn invalid_options_fail_before_hooks() {
    let p = Project::new();
    p.config(json!({"protocol":"command","command":["true"],"setup":[["touch","ran"]]}));
    for pair in [
        ["--timout", "10"],
        ["-j", "wrong"],
        ["--shard", "0/5"],
        ["--shard", "4/3"],
        ["--timeout", "0"],
        ["--suites", "0"],
        ["--protocol", "worker"],
        ["--vybex", "exe"],
    ] {
        p.call(&["run", "cases", pair[0], pair[1]], 1);
    }
    assert!(!p.0.join("ran").exists());
}

#[test]
fn plan_freezes_urls_and_shards_partition_without_rediscovery() {
    let p = Project::new();
    p.config(json!({"protocol":"command","command":["true"],"setup":[["touch","ran"]],
        "services":[{"name":"fixture","command":["false"],"ready":{"stdout":"READY"}}],
        "discovery_command":["sh","-c","echo called >> calls; printf '%s\\n' 'a b?x=1#z' 'a b?x=2#z' c d e c"]}));
    let text = p.text(&[
        "plan",
        "cases",
        "--write-manifest",
        "inventory",
        "--timeout",
        "7",
    ]);
    assert!(
        text.contains("Total: 5 cases")
            && text.contains("Services: fixture")
            && text.contains("Timeout: 7s")
    );
    assert!(!p.0.join("ran").exists());
    let mut got = vec![];
    for shard in ["1/3", "2/3", "3/3"] {
        let text = p.text(&["run", "--manifest", "inventory", "--list", "--shard", shard]);
        got.extend(text.lines().map(str::to_owned));
    }
    got.sort();
    assert_eq!(got, ["a b?x=1#z", "a b?x=2#z", "c", "d", "e"]);
    assert_eq!(fs::read_to_string(p.0.join("calls")).unwrap(), "called\n");
    p.call(
        &[
            "plan",
            "--manifest",
            "inventory",
            "--write-manifest",
            "inventory",
        ],
        1,
    );
}

#[test]
fn command_parameters_map_markers_suffixes_and_units_to_literal_arguments() {
    let p = Project::new();
    p.config(json!({"protocol":"command","tests":"cases","command":["sh","check.sh","{file}"],
      "marker":"check:","test_params":{"mode_header":"mode:","exit_header":"exit:","units_header":"units:",
        "suffixes":{".bad":"reject"},"modes":{"compile":{"args":["-c"],"env":{"MODE":"parse"}},
        "reject":{"expect_exit":"nonzero"}}}}));
    p.write(
        "check.sh",
        r#"case "$1" in
        -c) test "$MODE $2 $3" = "parse cases/a.bad cases/other" ;;
        cases/b.bad) exit 8 ;;
        cases/c) exit 3 ;;
        *) exit 1 ;;
    esac"#,
    );
    p.write("cases/a.bad", "# check: a\n# mode: compile\n# units: other");
    p.write("cases/b.bad", "# check: b");
    p.write("cases/c", "# check: c\n# exit: 3");
    p.write("cases/other", "ignored");
    assert!(p.text(&["run", "cases"]).contains("3 ok"));
    p.write("cases/d", "# check: d\n# mode: undeclared");
    p.call(&["run", "cases/d"], 1);
}

#[test]
fn reports_replay_failures_preserve_variants_and_compare_different_drivers() {
    let p = Project::new();
    p.config(json!({"protocol":"command","tests":"cases","command":["false"],"results":"out"}));
    p.write("cases/a & b", "");
    p.write("cases/c", "");
    p.call(&["run", "cases", "--json", "--junit", "ci/results.xml"], 1);
    let before = p.report("out");
    let xml = fs::read_to_string(p.0.join("ci/results.xml")).unwrap();
    assert!(xml.contains("a &amp; b") && xml.contains("failures=\"2\""));
    // The junit-10 schema permits at most three fractional digits.
    for attribute in xml.split(" time=\"").skip(1) {
        let seconds = attribute.split('"').next().unwrap();
        assert_eq!(seconds.split_once('.').unwrap().1.len(), 3, "{seconds}");
    }
    assert_eq!(
        p.text(&["run", "--failed", "--list"]),
        "cases/a & b\ncases/c\n"
    );
    p.text(&[
        "run",
        "--runtime",
        "true",
        "--rerun",
        &before,
        "--failed",
        "--json",
        "--results",
        "after",
    ]);
    let after = p.report("after");
    assert_eq!(
        p.text(&["run", "--rerun", &after, "--list", "--failed"]),
        ""
    );
    let diff: Value =
        serde_json::from_str(&p.text(&["compare", &before, &after, "--json"])).unwrap();
    assert_eq!(diff["fixes"], json!(["a & b", "c"]));
    assert_eq!(diff["shared"], 2);
}

#[test]
fn structured_verdict_retirement_is_reaped_before_the_next_case() {
    let p = Project::new();
    p.write("cases/1", "");
    p.write("cases/2", "");
    p.write(
        "worker.sh",
        r#"echo READY
while IFS= read -r path; do
 if test -f previous && kill -0 "$(cat previous)" 2>/dev/null; then exit 9; fi
 echo $$ > previous
 echo $$ >> boots
 printf '{"path":"%s","result":"PASS","retire":true}\n' "$path"
done"#,
    );
    p.text(&[
        "run",
        "cases",
        "--runtime",
        "sh worker.sh",
        "--protocol",
        "worker",
        "-j",
        "1",
    ]);
    assert_eq!(
        fs::read_to_string(p.0.join("boots"))
            .unwrap()
            .lines()
            .count(),
        2
    );
}

#[test]
fn benchmark_alternates_and_refuses_to_claim_speedup_after_state_leak() {
    let p = Project::new();
    p.write("cases/a", "");
    p.write("cases/b", "");
    p.write(
        "worker.sh",
        r#"echo READY
verdict=PASS
while IFS= read -r path; do
 printf '{"path":"%s","result":"%s"}\n' "$path" "$verdict"
 if test -e leak; then verdict=FAIL; fi
done"#,
    );
    let args = [
        "bench",
        "cases",
        "--runtime",
        "sh worker.sh --worker",
        "--repeat",
        "2",
        "-j",
        "1",
        "--json",
    ];
    let metrics: Value = serde_json::from_str(&p.text(&args)).unwrap();
    assert!(metrics["speedup"].is_number());
    assert_eq!(
        metrics["samples"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["processes"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [1, 2, 2, 1]
    );
    p.write("leak", "");
    let bad: Value = serde_json::from_slice(&p.call(&args, 1).stdout).unwrap();
    assert_eq!(bad["consistent"], false);
    assert!(bad["speedup"].is_null());
}

#[test]
fn tap_is_clean_on_stdout_and_can_be_consumed_again() {
    let p = Project::new();
    p.write(
        "cases/pass",
        "TAP version 13\n  ok 1 - nested\nok 1 - parent\n1..1\n",
    );
    p.write("cases/skip", "1..1\nok 1 - later # SKIP\n");
    p.write("cases/fail", "1..1\nnot ok 1 - broken\n");
    p.config(
        json!({"protocol":"command","command":["cat"],"result_format":"tap",
                    "setup":[["echo","setup"]],"teardown":[["echo","teardown"]]}),
    );
    let out = p.call(
        &["run", "cases", "--tap", "-", "--junit", "ci.xml", "-j", "1"],
        1,
    );
    let tap = String::from_utf8(out.stdout).unwrap();
    assert!(tap.starts_with("TAP version 13\n1..3\nnot ok 1 - cases/fail\n"));
    assert!(tap.ends_with("ok 2 - cases/pass\nok 3 - cases/skip # SKIP\n"));
    assert!(!tap.contains("setup") && !tap.contains("teardown"));
    p.write("rerun.tap", &tap);
    p.call(&["run", "rerun.tap", "--tap", "out/results.tap"], 1);
    assert!(
        fs::read_to_string(p.0.join("out/results.tap"))
            .unwrap()
            .contains("not ok 1 - rerun.tap")
    );
    let xml = fs::read_to_string(p.0.join("ci.xml")).unwrap();
    assert!(xml.contains("failures=\"1\"") && xml.contains("skipped=\"1\""));
}

#[test]
fn tap_does_not_turn_crashes_or_nonzero_exits_into_passes() {
    let p = Project::new();
    p.write("cases/ok", "1..1\nok 1\n");
    p.write("driver.sh", "cat \"$1\"; exit 2");
    p.call(
        &[
            "run",
            "cases",
            "--runtime",
            "sh driver.sh",
            "--result-format",
            "tap",
        ],
        1,
    );
    p.write("driver.sh", "cat \"$1\"; kill -TERM $$");
    p.call(
        &[
            "run",
            "cases",
            "--runtime",
            "sh driver.sh",
            "--result-format",
            "tap",
        ],
        1,
    );
}

#[test]
fn benchmark_does_not_reward_a_broken_worker() {
    let p = Project::new();
    p.write("cases/one", "");
    let out = p.call(
        &[
            "bench",
            "cases",
            "--runtime",
            "false --worker",
            "--repeat",
            "1",
            "--json",
        ],
        1,
    );
    let metrics: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(metrics["speedup"].is_null());
    assert_eq!(metrics["healthy"], false);
}
