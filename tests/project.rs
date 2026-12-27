#![cfg(unix)]
use serde_json::{Value, json};
use std::{
    fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};

struct Fixture(PathBuf);
impl Fixture {
    fn new(config: Value) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = loop {
            let dir = std::env::temp_dir().join(format!(
                "runner-project-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&dir) {
                Ok(()) => break dir,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("creating {}: {e}", dir.display()),
            }
        };
        fs::create_dir(dir.join("nested")).unwrap();
        fs::write(dir.join("testrunner.json"), config.to_string()).unwrap();
        Self(dir)
    }
    fn run(&self, args: &[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_testrunner"))
            .current_dir(self.0.join("nested"))
            .arg("run")
            .args(args)
            .output()
            .unwrap()
    }
    fn results(&self) -> Value {
        let path = fs::read_dir(self.0.join("out"))
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|e| e == "json"))
            .unwrap();
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn command_from_subdirectory_preserves_arguments_and_filters() {
    let f = Fixture::new(
        json!({"protocol":"command","command":["sh","-c","test \"$1\" = 'nested/a b.abc' && test \"$TOKEN\" = ok","cmd","{file}"],
        "env":{"TOKEN":"ok"},"extensions":["abc"],"exclude":["fixture"],"jobs":1}),
    );
    for name in ["a b.abc", "ignored.txt", "fixture.abc"] {
        fs::write(f.0.join("nested").join(name), "").unwrap();
    }
    let out = f.run(&[".", "--list"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8(out.stdout).unwrap().trim(),
        "nested/a b.abc"
    );
    let out = f.run(&["a b.abc"]);
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn batch_crash_requeues_only_unreported_work_and_identity_keeps_url() {
    let f = Fixture::new(
        json!({"protocol":"jsonl","jobs":1,"results":"out","timeout":4,
        "suites":{"pages":"source"},"discovery_command":["sh","list.sh","{target}"],
        "command":["sh","batch.sh","{files}"]}),
    );
    fs::write(
        f.0.join("list.sh"),
        "printf '%s\\n' a/b/same.html a/b/same.svg b/b/same.html 'b/b/same.html?q=/x#id'",
    )
    .unwrap();
    fs::write(
        f.0.join("batch.sh"),
        r#"for file do
        echo "$file" >> seen
        case "$file" in *.svg) exit 3;; esac
        printf '{"path":"%s","result":"PASS"}\n' "$file"
    done"#,
    )
    .unwrap();
    let out = f.run(&["pages", "--json", "--save"]);
    assert!(!out.status.success(), "{out:?}");
    let report = f.results();
    assert_eq!(report["passed"], 3);
    assert_eq!(report["errors"], 1);
    assert_eq!(
        fs::read_to_string(f.0.join("seen"))
            .unwrap()
            .lines()
            .count(),
        4
    );
    let rows = report["executions"].as_array().unwrap();
    let ids = rows
        .iter()
        .map(|row| format!("{}/{}", row["category"], row["name"]))
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(ids.len(), 4);
    assert!(rows.iter().any(|r| r["name"] == "same.html?q=/x#id"));
}

#[test]
fn timeout_and_bad_records_cannot_hide_the_next_case() {
    let f = Fixture::new(
        json!({"protocol":"jsonl","jobs":1,"results":"out","timeout":1,
        "command":["sh","batch.sh","{files}"],"extensions":["test"]}),
    );
    for name in ["a.test", "b.test", "c.test"] {
        fs::write(f.0.join("nested").join(name), "").unwrap();
    }
    fs::write(
        f.0.join("batch.sh"),
        r#"for file do
        case "$file" in *a.test) sleep 8;; *b.test) echo junk;; *)
          printf '{"path":"%s","result":"PASS"}\n' "$file";; esac
    done"#,
    )
    .unwrap();
    let out = f.run(&[".", "--json"]);
    assert!(!out.status.success(), "{out:?}");
    let report = f.results();
    assert_eq!(report["timeouts"], 1);
    assert_eq!(report["errors"], 1);
    assert_eq!(report["passed"], 1);
}

#[test]
fn absolute_discovered_paths_keep_argv_and_portable_report_ids() {
    let f = Fixture::new(json!({
        "protocol":"jsonl","jobs":1,"results":"out","timeout":4,"tests":"nested",
        "suites":{"suite":"nested/source"},
        "discovery_command":["sh","-c","echo \"$PWD/$1/page.html?id=5#top\"","list","{target}"],
        "command":["sh","batch.sh","{files}"]
    }));
    fs::write(
        f.0.join("batch.sh"),
        r#"test "$1" = "$PWD/nested/source/page.html?id=5#top" || exit 1
printf '{"path":"%s","result":"PASS"}\n' "$1"
"#,
    )
    .unwrap();
    let out = f.run(&["suite", "--json"]);
    assert!(out.status.success(), "{out:?}");
    let report = f.results();
    let row = &report["executions"][0];
    assert_eq!(row["category"], "source");
    assert_eq!(row["name"], "page.html?id=5#top");
    assert!(row["path"].as_str().unwrap().starts_with('/'));
}

#[test]
fn stalled_discovery_has_a_deadline() {
    let f = Fixture::new(json!({
        "protocol":"command","timeout":1,"discovery_command":["sh","-c","sleep 8"],"command":["true"]
    }));
    let out = f.run(&[".", "--list"]);
    assert!(!out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("timed out"),
        "{out:?}"
    );
}

#[test]
fn saved_alias_resolves_in_summary_and_dashboard() {
    let f = Fixture::new(json!({
        "protocol":"command", "command":["true"], "jobs":1, "results":"out",
        "suites":{"quick":"nested"}, "extensions":["abc"]
    }));
    fs::write(f.0.join("nested/test.abc"), "").unwrap();
    let out = f.run(&["quick", "--save"]);
    assert!(out.status.success(), "{out:?}");
    for (command, expected) in [
        (vec!["summary", "quick"], "1 passed"),
        (vec!["dashboard"], "quick"),
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_testrunner"))
            .current_dir(f.0.join("nested"))
            .args(command)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains(expected),
            "{out:?}"
        );
    }
}

#[test]
fn list_with_closed_stdout_is_successful() {
    use std::process::Stdio;
    let f = Fixture::new(json!({
        "protocol":"command", "command":["true"], "jobs":1,
        "discovery_command":["sh","-c","i=0; while [ $i -lt 5000 ]; do echo long-test-path-$i; i=$((i+1)); done"]
    }));
    let mut child = Command::new(env!("CARGO_BIN_EXE_testrunner"))
        .current_dir(f.0.join("nested"))
        .args(["run", ".", "--list"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    assert!(child.wait().unwrap().success());
}

#[test]
fn explicit_query_and_fragment_resolve_under_test_root() {
    let f = Fixture::new(json!({
        "protocol":"jsonl", "jobs":1, "tests":"cases", "results":"out",
        "discovery_command":["sh","-c","echo \"$1\"","list","{target}"],
        "command":["sh","batch.sh","{files}"]
    }));
    fs::create_dir_all(f.0.join("cases/css")).unwrap();
    fs::write(f.0.join("cases/css/foo.html"), "").unwrap();
    fs::write(
        f.0.join("batch.sh"),
        r#"test "$1" = 'cases/css/foo.html?bar=/a#x' || exit 1
printf '{"path":"%s","result":"PASS"}\n' "$1"
"#,
    )
    .unwrap();
    let out = f.run(&["css/foo.html?bar=/a#x", "--json"]);
    assert!(out.status.success(), "{out:?}");
    let report = f.results();
    assert_eq!(report["executions"][0]["name"], "foo.html?bar=/a#x");
    assert_eq!(report["executions"][0]["category"], "css");
    let out = f.run(&["css/missing.html?x", "--list"]);
    assert!(!out.status.success(), "{out:?}");
}

#[test]
fn nested_test_root_and_project_root_emit_identical_slugs() {
    let f = Fixture::new(json!({
        "protocol":"command", "jobs":1, "tests":"nested", "command":["true"]
    }));
    fs::write(f.0.join("nested/test one.js"), "").unwrap();
    for dir in [f.0.clone(), f.0.join("nested")] {
        let out = Command::new(env!("CARGO_BIN_EXE_testrunner"))
            .current_dir(dir)
            .args(["run", "test one.js"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("test true/test one.js ... ok"),
            "{out:?}"
        );
    }
}

#[test]
fn external_decoder_reads_versioned_streams_exit_status_and_sidecar() {
    let f = Fixture::new(json!({
        "protocol":"command","command":["sh","tool.sh","{file}"],
        "result_adapter":["sh","decoder.sh","fixed arg"],"env":{"FORMAT":"custom"},
        "results":"out","timeout":5, "jobs":1
    }));
    fs::write(f.0.join("nested/test one"), "").unwrap();
    fs::write(
        f.0.join("tool.sh"),
        r#"echo "done" > "$1.result"
echo "custom verdict"
echo "diagnostic" >&2
exit 7
"#,
    )
    .unwrap();
    fs::write(
        f.0.join("decoder.sh"),
        r#"set -e
test "$1" = 'fixed arg'
test "$#" = 1
test "$FORMAT" = custom
cat > request
test "$(cat 'nested/test one.result')" = done
echo '{"version":1,"result":"PASS","message":"accepted exit 7"}'
"#,
    )
    .unwrap();
    let out = f.run(&["test one", "--json"]);
    assert!(out.status.success(), "{out:?}");
    let request: Value = serde_json::from_slice(&fs::read(f.0.join("request")).unwrap()).unwrap();
    assert_eq!(request["version"], 1);
    assert_eq!(request["path"], "nested/test one");
    assert_eq!(request["exit_code"], 7);
    assert_eq!(request["success"], false);
    assert_eq!(request["stdout"], "custom verdict\n");
    assert_eq!(request["stderr"], "diagnostic\n");
    assert_eq!(request["stdout_truncated"], false);
    assert_eq!(request["stderr_truncated"], false);
    assert!(request["duration_ms"].is_number());
    assert_eq!(f.results()["executions"][0]["message"], "accepted exit 7");
}

#[test]
fn decoder_errors_and_deadline_do_not_block_following_cases() {
    let f = Fixture::new(json!({
        "protocol":"command","command":["true"],
        "result_adapter":["sh","decoder.sh"],"results":"out","timeout":1,"jobs":1
    }));
    for name in [
        "bad", "exit", "large", "slow", "unknown", "version", "works",
    ] {
        fs::write(f.0.join("nested").join(name), "").unwrap();
    }
    fs::write(
        f.0.join("decoder.sh"),
        r#"request=$(cat)
case "$request" in
  *nested/bad*) echo "bad JSON";;
  *nested/exit*) echo '{"version":1,"result":"PASS"}'; exit 7;;
  *nested/large*) printf '%70000s' ' ';;
  *nested/slow*) sleep 8;;
  *nested/unknown*) echo '{"version":1,"result":"maybe"}';;
  *nested/version*) echo '{"version":2,"result":"PASS"}';;
  *nested/works*) echo '{"version":1,"result":"PASS"}';;
esac
"#,
    )
    .unwrap();
    let out = f.run(&[".", "--json"]);
    assert!(!out.status.success(), "{out:?}");
    let report = f.results();
    assert_eq!(report["passed"], 1, "{report}");
    assert_eq!(report["errors"], 5, "{report}");
    assert_eq!(report["timeouts"], 1, "{report}");
}

#[test]
fn decoder_input_retains_bounded_prefix_and_marks_truncation() {
    let f = Fixture::new(json!({
        "protocol":"command","command":["sh","-c","printf '%120000s' ' '; printf '%100000s' ' ' >&2"],
        "result_adapter":["sh","-c","cat > request; echo '{\"version\":1,\"result\":\"FAIL\",\"message\":\"rejected\"}'"],
        "results":"out","timeout":5,"jobs":1
    }));
    fs::write(f.0.join("nested/a"), "").unwrap();
    let out = f.run(&["a", "--json"]);
    assert!(!out.status.success(), "{out:?}");
    assert_eq!(f.results()["failed"], 1);
    let request: Value = serde_json::from_slice(&fs::read(f.0.join("request")).unwrap()).unwrap();
    for key in ["stdout", "stderr"] {
        assert_eq!(request[key].as_str().unwrap().len(), 65536);
        assert_eq!(request[format!("{key}_truncated")], true);
    }
}

#[test]
fn decoder_settings_require_command_and_program() {
    for (protocol, argv) in [("jsonl", vec!["decoder"]), ("command", vec![])] {
        let f = Fixture::new(json!({"protocol":protocol,"command":["true"],"result_adapter":argv}));
        let out = f.run(&[".", "--list"]);
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("result_adapter"),
            "{out:?}"
        );
    }
}

#[test]
fn skipped_cases_are_completed_but_not_failures() {
    let f = Fixture::new(json!({
        "protocol":"jsonl","jobs":1,"results":"out","suites":{"quick":"nested"},
        "command":["sh","batch.sh","{files}"]
    }));
    fs::write(
        f.0.join("batch.sh"),
        r#"for file do
result=${file##*/}
printf '{"path":"%s","result":"%s"}\n' "$file" "$result"
done"#,
    )
    .unwrap();
    for name in ["PASS", "FAIL", "SKIP"] {
        fs::write(f.0.join("nested").join(name), "").unwrap();
    }
    let out = f.run(&["quick", "--save", "--json", "--verbose"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!out.status.success(), "{out:?}");
    assert!(
        stdout.contains("1 ok / 1 fail (33.3% fail) / 1 skip"),
        "{stdout}"
    );
    assert!(!stdout.contains("FAIL sh/nested/SKIP"), "{stdout}");
    let report = f.results();
    assert_eq!(report["skipped"], 1);
    assert_eq!(report["total"], 3);
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_testrunner"))
            .current_dir(f.0.join("nested"))
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout)
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    let summary = run(&["summary", "quick"]);
    assert!(
        summary.contains("1 passed, 1 failed (33.3%), 1 skipped of 3"),
        "{summary}"
    );
    let dashboard = run(&["dashboard"]);
    assert!(
        dashboard.contains("quick 33.3% 1 1 0 1 3 100%"),
        "{dashboard}"
    );
    for name in ["PASS", "FAIL"] {
        fs::remove_file(f.0.join("nested").join(name)).unwrap();
    }
    let out = f.run(&["quick", "--save"]);
    assert!(out.status.success(), "{out:?}");
    let dashboard = run(&["dashboard"]);
    assert!(
        dashboard.contains("quick 0.0% 0 0 0 1 1 100%"),
        "{dashboard}"
    );
}

#[test]
fn explicit_profile_requires_project() {
    let f = Fixture::new(json!({}));
    fs::remove_file(f.0.join("testrunner.json")).unwrap();
    let out = f.run(&[".", "--list", "--profile", "unknown"]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("--profile requires a project config"),
        "{out:?}"
    );
}

#[test]
fn installation_can_be_identified_without_loading_project_settings() {
    let f = Fixture::new(json!({"invalid": true}));
    for args in [
        &["--help"][..],
        &["run", "--help"],
        &["summary", "-h"],
        &["dashboard", "--help"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_testrunner"))
            .current_dir(&f.0)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stdout).contains("testrunner.json"));
    }
    let out = Command::new(env!("CARGO_BIN_EXE_testrunner"))
        .current_dir(&f.0)
        .arg("--version")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8(out.stdout).unwrap().trim(),
        concat!("testrunner ", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn dashboard_shows_categories_until_a_full_directory_suite_is_saved() {
    let f = Fixture::new(json!({
        "protocol":"worker", "command":["driver"], "directory_suites":true, "tests":"cases", "results":"out"
    }));
    fs::create_dir_all(f.0.join("cases/go")).unwrap();
    let saved = f.0.join("out/saved");
    fs::create_dir_all(&saved).unwrap();
    let log = "running 1 tests\ntest go/json/example ... ok\ntest result: ok. 1 passed\n";
    let dashboard = || {
        let out = Command::new(env!("CARGO_BIN_EXE_testrunner"))
            .current_dir(f.0.join("nested"))
            .arg("dashboard")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    fs::write(saved.join("cases.go.json.txt"), log).unwrap();
    fs::write(saved.join("cases.go.json.example.go.txt"), log).unwrap();
    let categories = dashboard();
    assert!(categories.contains("cases.go.json"));
    assert!(categories.contains("may overlap"));
    assert!(!categories.contains("TOTAL"));
    fs::write(saved.join("cases.go.txt"), log).unwrap();
    let suites = dashboard();
    assert!(!suites.contains("cases.go.json"));
    assert!(suites.contains("TOTAL"));
    assert_eq!(suites.matches("100.0%").count(), 2);
}

#[test]
fn persistent_worker_reuses_process_across_suites_and_cold_isolates_cases() {
    for cold in [false, true] {
        let f = Fixture::new(json!({
            "protocol":"worker", "jobs":1, "results":"out", "timeout":4,
            "command":["sh","driver.sh"],"env":{"TOKEN":"ok"},
            "discovery_command":["sh","-c","printf '%s\\n' \"$1/a b.html?q=/x#id\" \"$1/c.html\"","list","{target}"],
            "suites":{"one":"pages","two":"other"}
        }));
        fs::write(
            f.0.join("driver.sh"),
            r#"test "$TOKEN" = ok && test "$#" = 0 || exit 2
printf 'READY\r\n'
while IFS= read -r file; do
  echo "$$" >> pids
  printf '{"path":"%s","result":"PASS"}\n' "$file"
done
echo shutdown >> stopped
"#,
        )
        .unwrap();
        let mut args = vec!["one", "two", "--suites", "1", "--json", "--save"];
        if cold {
            args.push("--cold");
        }
        let out = f.run(&args);
        assert!(out.status.success(), "{out:?}");
        let report = f.results();
        assert_eq!(report["passed"], 4);
        let pids = fs::read_to_string(f.0.join("pids")).unwrap();
        assert_eq!(pids.lines().count(), 4);
        let expected = if cold { 4 } else { 1 };
        assert_eq!(
            pids.lines().collect::<std::collections::HashSet<_>>().len(),
            expected
        );
        assert_eq!(
            fs::read_to_string(f.0.join("stopped"))
                .unwrap()
                .lines()
                .count(),
            expected
        );
    }
}

#[test]
fn worker_restarts_only_after_bad_responses_crashes_or_deadlines() {
    let f = Fixture::new(json!({
        "protocol":"worker","jobs":1,"results":"out","timeout":1,
        "command":["sh","driver.sh"],"extensions":["test"]
    }));
    for name in ["a", "b", "c", "d", "e", "f", "g", "h"] {
        fs::write(f.0.join(format!("nested/{name}.test")), "").unwrap();
    }
    fs::write(
        f.0.join("driver.sh"),
        r#"echo READY
while IFS= read -r file; do
  echo "$$ $file" >> seen
  result=PASS
  case "$file" in
    */a.test) result=FAIL;;
    */c.test) echo invalid; continue;;
    */d.test) exit 3;;
    */e.test) sleep 10;;
    */f.test) file=wrong;;
    */g.test) result=PANIC;;
  esac
  printf '{"path":"%s","result":"%s"}\n' "$file" "$result"
done
"#,
    )
    .unwrap();
    let out = f.run(&[".", "--json"]);
    assert!(!out.status.success());
    let report = f.results();
    assert_eq!(report["passed"], 2, "{report}");
    assert_eq!(report["errors"], 4, "{report}");
    assert_eq!(report["timeouts"], 1);
    let seen = fs::read_to_string(f.0.join("seen")).unwrap();
    let pids: Vec<_> = seen.lines().map(|s| s.split_once(' ').unwrap().0).collect();
    assert_eq!(pids.len(), 8);
    assert_eq!(pids[0], pids[1]);
    assert_eq!(pids[1], pids[2]);
    assert!(pids[2..].windows(2).all(|pair| pair[0] != pair[1]));
}

#[test]
fn worker_startup_is_timed_and_rejects_unexpected_banners() {
    let f = Fixture::new(json!({
        "protocol":"worker","jobs":1,"results":"out","timeout":1,
        "command":["sh","driver.sh"]
    }));
    for name in ["a", "b", "c"] {
        fs::write(f.0.join("nested").join(name), "").unwrap();
    }
    fs::write(
        f.0.join("driver.sh"),
        r#"if test ! -e boot; then touch boot; sleep 10; fi
if test ! -e banner; then touch banner; echo bogus; exit 1; fi
echo READY
IFS= read -r file
printf '{"path":"%s","result":"PASS"}\n' "$file"
"#,
    )
    .unwrap();
    let out = f.run(&[".", "--json"]);
    assert!(!out.status.success());
    let report = f.results();
    assert_eq!(report["timeouts"], 1);
    assert_eq!(report["errors"], 1);
    assert_eq!(report["passed"], 1);
    assert!(
        report["executions"][0]["message"]
            .as_str()
            .unwrap()
            .contains("READY")
    );
}

#[test]
fn worker_rejects_batch_arguments_and_multiline_requests_before_dispatch() {
    let f = Fixture::new(json!({
        "protocol":"worker","command":["unused","{files}"]
    }));
    let invalid = f.run(&[".", "--list"]);
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("invalid command placeholder"));
    fs::write(
        f.0.join("testrunner.json"),
        r#"{"protocol":"worker","command":["unused"]}"#,
    )
    .unwrap();
    fs::write(f.0.join("nested/two\nlines"), "").unwrap();
    let invalid = f.run(&[".", "--list"]);
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("invalid worker path"));
}

fn service_project(service: &str) -> Value {
    json!({
        "protocol":"command", "command":["sh","-c","echo ran >> actions"],
        "results":"out", "env":{"TOKEN":"configured"},
        "setup":[["sh","-c","echo setup >> actions"]],
        "services":[{"name":"fixture","command":["sh","-c",service],
                     "ready":{"stdout":"READY"},"timeout":2}],
        "teardown":[["sh","-c","echo teardown >> actions"]]
    })
}

#[test]
fn service_once_before_discovery_and_hooks_skipped_for_list() {
    let mut config = service_project(
        "test \"$TOKEN\" = configured || exit 9; echo $$ > pid; echo boot >> actions; \
         echo log >&2; printf RE; sleep .05; echo ready >> actions; printf 'ADY\\r\\n'; exec sleep 30",
    );
    config["discovery_command"] =
        json!(["sh", "-c", "echo discover >> actions; printf 'a\\nb\\n'"]);
    let f = Fixture::new(config);
    let list = f.run(&[".", "--list"]);
    assert!(list.status.success(), "{list:?}");
    assert_eq!(
        fs::read_to_string(f.0.join("actions")).unwrap(),
        "discover\n"
    );
    assert!(!f.0.join("out").exists());
    let run = f.run(&[".", "-j", "2", "--json"]);
    assert!(run.status.success(), "{run:?}");
    assert_eq!(
        fs::read_to_string(f.0.join("actions")).unwrap(),
        "discover\nsetup\nboot\nready\ndiscover\nran\nran\nteardown\n"
    );
    let log = fs::read_dir(f.0.join("out"))
        .unwrap()
        .flatten()
        .find(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("service-fixture-")
        })
        .unwrap();
    let text = fs::read_to_string(log.path()).unwrap();
    assert!(text.contains("log") && text.contains("READY"));
    let pid: i32 = fs::read_to_string(f.0.join("pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
}

#[test]
fn startup_failure_and_timeout_run_teardown_without_tests() {
    for (service, error) in [
        ("exit 17", "exited unexpectedly"),
        (
            "echo READY >&2; echo NOTREADY; exec sleep 20",
            "readiness timed out",
        ),
    ] {
        let mut config = service_project(service);
        config["services"][0]["timeout"] = json!(1);
        let f = Fixture::new(config);
        let run = f.run(&[".", "--json"]);
        assert!(!run.status.success());
        assert!(
            String::from_utf8_lossy(&run.stderr).contains(error),
            "{run:?}"
        );
        assert_eq!(
            fs::read_to_string(f.0.join("actions")).unwrap(),
            "setup\nteardown\n"
        );
    }
}

#[test]
fn service_crash_aborts_inflight_work_without_a_score() {
    let mut config =
        service_project("echo READY; while ! test -f started; do sleep .02; done; exit 12");
    config["command"] = json!(["sh", "-c", "touch started; exec sleep 15"]);
    let f = Fixture::new(config);
    fs::write(f.0.join("nested/a"), "").unwrap();
    let start = std::time::Instant::now();
    let run = f.run(&[".", "--json", "--save"]);
    assert!(start.elapsed().as_secs() < 6);
    assert!(!run.status.success());
    assert!(
        String::from_utf8_lossy(&run.stderr).contains("service fixture exited unexpectedly"),
        "{run:?}"
    );
    assert!(
        !fs::read_dir(f.0.join("out"))
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("run_"))
    );
    assert_eq!(
        fs::read_to_string(f.0.join("actions")).unwrap(),
        "setup\nteardown\n"
    );
}

#[test]
fn hook_errors_are_fatal_and_cleanup_continues() {
    for failing in ["setup", "teardown"] {
        let mut config = service_project("echo READY; exec sleep 10");
        config[failing]
            .as_array_mut()
            .unwrap()
            .insert(0, json!(["sh", "-c", "exit 13"]));
        let f = Fixture::new(config);
        fs::write(f.0.join("nested/a"), "").unwrap();
        let run = f.run(&["."]);
        assert!(!run.status.success());
        assert!(String::from_utf8_lossy(&run.stderr).contains(&format!("{failing} failed")));
        assert!(
            fs::read_to_string(f.0.join("actions"))
                .unwrap()
                .ends_with("teardown\n")
        );
    }
}

#[test]
fn service_can_finish_before_teardown_after_a_failed_case() {
    let mut config = service_project(
        "trap 'echo stopped >> actions; exit 0' TERM; echo READY; while :; do sleep .05; done",
    );
    config["command"] = json!(["sh", "-c", "echo failed >> actions; exit 1"]);
    let f = Fixture::new(config);
    fs::write(f.0.join("nested/a"), "").unwrap();
    let run = f.run(&["."]);
    assert_eq!(run.status.code(), Some(1));
    assert_eq!(
        fs::read_to_string(f.0.join("actions")).unwrap(),
        "setup\nfailed\nstopped\nteardown\n"
    );
}
