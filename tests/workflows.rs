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
        ["--protocol", "ready"],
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
        "ready",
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

#[test]
fn bazel_worker_preserves_ready_verdicts_and_retires_between_cases() {
    let p = Project::new();
    p.write("cases/1 a", "");
    p.write("cases/2", "");
    p.write("cases/3", "");
    p.write(
        "driver.py",
        r#"
import json, sys
assert sys.argv[1:] == ['--persistent_worker']
def reply(code, output):
    print(json.dumps(dict(requestId=0, exitCode=code, output=output)), flush=True)
def read(line):
    r = json.loads(line)
    assert r['requestId'] == 0 and r['inputs'] == []
    return r['arguments']
assert read(input()) == ['--testrunner', 'ready']
with open('boots','a') as f: print('boot',file=f)
reply(0,'READY')
for line in sys.stdin:
    path, = read(line)
    name = path.split('/')[-1]
    if name == '2':
        reply(0,json.dumps(dict(path=path, result='SKIP', retire=True)))
    else:
        reply(0,json.dumps(dict(path=path, result='PASS')))
"#,
    );
    p.config(
        json!({"protocol":"bazel","bazel_format":"json","bazel_ready":true,
        "command":["python3","driver.py","--persistent_worker"], "jobs":1,"results":"out"}),
    );
    p.text(&["run", "cases", "--json"]);
    let report: Value = serde_json::from_slice(&fs::read(p.report("out")).unwrap()).unwrap();
    assert_eq!(report["protocol"], "bazel");
    assert_eq!(report["executions"][1]["result"], "skip");
    assert_eq!(
        fs::read_to_string(p.0.join("boots"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    let bench: Value =
        serde_json::from_str(&p.text(&["bench", "cases", "--repeat", "1", "--json"])).unwrap();
    for sample in bench["samples"].as_array().unwrap() {
        assert!(sample["mean_ready_ms"].is_number());
        assert_eq!(
            sample["processes"],
            if sample["mode"] == "warm" { 2 } else { 3 }
        );
    }
}

#[test]
fn bazel_args_expand_each_request_without_changing_the_probe_or_runtime_override() {
    let p = Project::new();
    p.write("cases/a b.dart", "");
    p.write(
        "worker.py",
        r#"
import json, sys
def request():
    return json.loads(input())['arguments']
if '--configured' in sys.argv:
    assert request() == ['--testrunner', 'ready']
    print(json.dumps(dict(output='READY')), flush=True)
    assert request() == ['--source', 'cases/a b.dart', '--output=cases/a b.dart.dill']
else:
    assert request() == ['cases/a b.dart']
print('{}', flush=True)
"#,
    );
    p.config(json!({
        "protocol":"bazel", "bazel_format":"json", "bazel_ready":true,
        "command":["python3","worker.py","--configured"],
        "bazel_args":["--source","{file}","--output={file}.dill"]
    }));
    p.text(&["run", "cases"]);
    p.text(&[
        "run",
        "cases",
        "--runtime",
        "python3 worker.py --persistent_worker --worker_protocol=json",
    ]);
}

#[test]
fn bazel_args_require_a_case_and_the_bazel_protocol() {
    let p = Project::new();
    for (protocol, args) in [
        ("command", vec!["{file}"]),
        ("bazel", vec!["--source"]),
        ("bazel", vec!["{file}", "{files}"]),
    ] {
        p.config(json!({"protocol":protocol, "command":["unused"], "bazel_args":args}));
        let out = p.call(&["run", "cases"], 1);
        assert!(String::from_utf8_lossy(&out.stderr).contains("bazel_args"));
    }
}

#[test]
fn bazel_runtime_inference_does_not_probe_unrelated_workers() {
    let p = Project::new();
    p.write("cases/a", "");
    p.write(
        "driver.py",
        r#"
import json,sys
for line in sys.stdin:
    r = json.loads(line)
    assert len(r['arguments']) == 1 and r['arguments'][0].endswith('a')
    print('{"output":"compiled"}',flush=True)
"#,
    );
    assert!(
        p.text(&[
            "run",
            "cases",
            "--runtime",
            "python3 driver.py --persistent_worker --worker_protocol=json"
        ])
        .contains("1 ok")
    );
    p.text(&["init", "--", "python3", "driver.py", "--persistent_worker"]);
    let config: Value =
        serde_json::from_slice(&fs::read(p.0.join("testrunner.json")).unwrap()).unwrap();
    assert_eq!(config["protocol"], "bazel");
}

#[test]
fn singleplex_worker_does_not_inherit_an_outer_pool_size() {
    let p = Project::new();
    p.write("cases/a", "");
    p.write(
        "peer.py",
        r#"
import json, os
assert int(os.environ.get('TESTRUNNER_WORKER_CONCURRENCY', 1)) == 1
print('READY', flush=True)
print(json.dumps(dict(path=input(), result='PASS')), flush=True)
"#,
    );
    p.config(json!({"protocol":"ready","command":["python3","peer.py"],
        "worker_concurrency":2,"worker_spares":0,"jobs":1,"timeout":5}));
    let out = Command::new(env!("CARGO_BIN_EXE_testrunner"))
        .env("TESTRUNNER_WORKER_CONCURRENCY", "4")
        .args(["run", "cases", "--worker-concurrency", "1"])
        .current_dir(&p.0)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("1 ok"));
}

#[test]
fn multiplex_refills_slots_while_an_older_request_is_pending() {
    for protocol in ["ready", "bazel"] {
        let p = Project::new();
        for case in ["1 a", "2", "3"] {
            p.write(&format!("cases/{case}"), "");
        }
        p.write(
            "peer.py",
            r#"
import json, os, sys
assert os.environ["TESTRUNNER_WORKER_CONCURRENCY"] == "2"
ready = sys.argv[1] == 'ready'
ids = set()
def read():
    r = json.loads(input())
    n = r["requestId"]
    assert n > 0 and n not in ids
    ids.add(n)
    return r
def reply(r, fail=False):
    if ready:
        row = dict(path=r['path'], requestId=r["requestId"], result="FAIL" if fail else "PASS")
    else:
        path, = r['arguments']
        assert path.startswith('--input=cases/')
        row = dict(requestId=r["requestId"], exitCode=int(fail), output=path)
    print(json.dumps(row), flush=True)
if ready:
    print("READY 2", flush=True)
else:
    probe = read()
    assert probe["arguments"] == ["--testrunner","ready"]
    print(json.dumps(dict(requestId=probe['requestId'], output="READY")), flush=True)
first, second = read(), read()
reply(second, True)
third = read()
reply(third)
reply(first)
"#,
        );
        let mut cfg = json!({"protocol":protocol,"command":["python3","peer.py",protocol],
            "jobs":1,"results":"out","timeout":4});
        if protocol == "bazel" {
            cfg["bazel_ready"] = json!(true);
            cfg["bazel_format"] = json!("json");
            cfg["bazel_args"] = json!(["--input={file}"]);
        }
        p.config(cfg);
        p.call(
            &[
                "run",
                "cases",
                "--worker-concurrency",
                "2",
                "--json",
                "--save",
            ],
            1,
        );
        let report: Value = serde_json::from_slice(&fs::read(p.report("out")).unwrap()).unwrap();
        assert_eq!(report["passed"], 2, "{report}");
        assert_eq!(report["failed"], 1);
        let rows = report["executions"].as_array().unwrap();
        assert!(
            rows.iter()
                .any(|r| r["path"] == "cases/2" && r["result"] == "fail")
        );
    }
}

#[test]
fn multiplex_rejects_bad_ids_and_accounts_for_interrupted_jobs() {
    for mode in ["unknown", "retire", "timeout", "eof", "old", "wrong_path"] {
        let p = Project::new();
        p.write("cases/a", "");
        p.write("cases/b", "");
        p.write(
            "peer.py",
            r#"
import json,sys,time
mode=sys.argv[1]
print('READY' if mode=='old' else 'READY 2',flush=True)
a,b=json.loads(input()),json.loads(input())
if mode=='eof':sys.exit(0)
if mode=='wrong_path':a['path']=b['path']
if mode=='unknown':a['requestId']=999
print(json.dumps(dict(a,result='PASS',retire=mode=='retire')),flush=True)
if mode=='timeout':time.sleep(20)
"#,
        );
        p.config(
            json!({"protocol":"ready","command":["python3","peer.py",mode],
          "jobs":1,"results":"out","worker_concurrency":2,"timeout":1}),
        );
        p.call(&["run", "cases", "--json"], 1);
        let report: Value = serde_json::from_slice(&fs::read(p.report("out")).unwrap()).unwrap();
        assert_eq!(report["total"], 2, "{report}");
        assert_eq!(
            report["passed"],
            i32::from(matches!(mode, "retire" | "timeout")),
            "{report}"
        );
        if mode == "timeout" {
            assert_eq!(report["timeouts"], 1, "{report}");
        } else {
            assert_eq!(
                report["errors"],
                if mode == "retire" { 1 } else { 2 },
                "{report}"
            );
        }
    }
}

#[test]
fn multiplex_limits_and_command_mode_are_checked_before_startup() {
    let p = Project::new();
    p.write("cases/a", "");
    for (protocol, width) in [("ready", 0), ("bazel", 65), ("command", 2), ("jsonl", 2)] {
        p.config(json!({"protocol":protocol,"worker_concurrency":width,"command":["unused"]}));
        let out = p.call(&["plan", "cases"], 1);
        assert!(String::from_utf8_lossy(&out.stderr).contains("worker_concurrency"));
    }
}

#[test]
fn timed_out_requests_are_cancelled_and_worker_remains_reusable() {
    for (protocol, width) in [("ready", 2), ("bazel", 2), ("bazel", 1)] {
        let p = Project::new();
        for name in ["a", "b", "c"] {
            p.write(&format!("cases/{name}"), "");
        }
        p.write(
            "peer.py",
            r#"
import json,sys
ready=sys.argv[1]=='ready'
width=int(sys.argv[2])
# A replacement process must not turn a broken exchange into a pass.
open('started', 'x').close()
def read():
    return json.loads(input())
def reply(row):
    if ready:
        row["result"]="PASS"
    else:
        row=dict(requestId=row["requestId"],exitCode=0)
    print(json.dumps(row),flush=True)
banner='READY 2' if width==2 else 'READY'
if ready:
    print(banner,flush=True)
else:
    probe=read()
    print(json.dumps(dict(requestId=probe["requestId"],output=banner)),flush=True)
slow=read()
if width==2:
    reply(read())
    reply(read())
cancel=read()
assert cancel==dict(requestId=slow["requestId"],cancel=True),cancel
print(json.dumps(dict(requestId=slow["requestId"],wasCancelled=True)),flush=True)
if width==1:
    reply(read())
    reply(read())
"#,
        );
        let mut cfg = json!({"command":["python3","peer.py",protocol,width.to_string()],
            "protocol":protocol,"worker_concurrency":width,"worker_cancellation":true,
            "jobs":1,"timeout":1,"results":"out"});
        if protocol == "bazel" {
            cfg["bazel_format"] = json!("json");
            cfg["bazel_ready"] = json!(true);
        }
        p.config(cfg);
        p.call(&["run", "cases", "--json"], 1);
        let report: Value = serde_json::from_slice(&fs::read(p.report("out")).unwrap()).unwrap();
        assert_eq!(report["timeouts"], 1, "{report}");
        assert_eq!(report["passed"], 2, "{report}");
        assert_eq!(report["errors"], 0, "{report}");
    }
}

#[test]
fn bazel_multiplex_rejects_a_mismatched_advertised_width() {
    let p = Project::new();
    p.write("cases/a", "");
    p.write(
        "peer.py",
        r#"
import json
probe=json.loads(input())
print(json.dumps(dict(requestId=probe["requestId"],output="READY 3")),flush=True)
assert not input()
"#,
    );
    p.config(
        json!({"command":["python3","peer.py"],"protocol":"bazel","bazel_format":"json",
        "bazel_ready":true,"worker_concurrency":2,"jobs":1,"timeout":3,"results":"out"}),
    );
    p.call(&["run", "cases", "--json"], 1);
    let report: Value = serde_json::from_slice(&fs::read(p.report("out")).unwrap()).unwrap();
    assert!(
        report["executions"][0]["message"]
            .as_str()
            .unwrap()
            .contains("READY 2"),
        "{report}"
    );
}

#[test]
fn rules_select_one_dependency_closure_per_invocation() {
    let p = Project::new();
    p.write("cases/a", "echo a >> actions");
    p.write("cases/b", "echo b >> actions");
    p.config(json!({
        "protocol":"command", "command":["sh","{file}"], "jobs":1,
        "setup":[["sh","-c","echo setup >> actions"]],
        "teardown":[["sh","-c","echo teardown >> actions"]],
        "rules":{
            "prepare":{"command":["sh","-c","echo prepare >> actions; touch 'source file'"],"outputs":["source file"]},
            "build":{"deps":["prepare"],"inputs":["source file"],"command":["sh","-c","echo build >> actions"]},
            "assets":{"deps":["prepare"],"command":["sh","-c","echo assets >> actions"]},
            "unused":{"command":["false"]}
        },
        "deps":["build"],
        "suites":{"one":"cases/a","two":{"path":"cases/b","deps":["assets","build"]}}
    }));
    let actions = || fs::read_to_string(p.0.join("actions")).unwrap();
    let plan = p.text(&["plan", "one", "two"]);
    assert_eq!(plan.matches("Rule prepare ").count(), 1);
    assert!(plan.find("Rule build ").unwrap() < plan.find("Rule assets ").unwrap());
    assert!(!plan.contains("unused"));
    assert_eq!(p.text(&["run", "two", "--list"]).trim(), "cases/b");
    assert!(!p.0.join("actions").exists());
    p.text(&["run", "one", "two"]);
    let lines = actions();
    assert!(
        lines.starts_with("setup\nprepare\nbuild\nassets\n"),
        "{lines}"
    );
    assert!(lines.ends_with("teardown\n"));
    assert_eq!(lines.lines().count(), 7);
    fs::remove_file(p.0.join("actions")).unwrap();
    p.text(&["build", "assets", "--list"]);
    assert!(!p.0.join("actions").exists());
    p.text(&["build", "assets"]);
    assert_eq!(actions(), "prepare\nassets\n");
    p.text(&["run", "one"]);
    assert_eq!(
        actions(),
        "prepare\nassets\nsetup\nprepare\nbuild\na\nteardown\n"
    );
}

#[test]
fn rules_supervise_a_shared_service_through_build_and_discovery() {
    let p = Project::new();
    p.write("cases/a", "echo case >> actions");
    p.config(json!({
        "protocol":"command","command":["sh","{file}"],
        "rules":{
            "web":{"command":["sh","-c","echo service >> actions; echo READY; exec sleep 30"],"ready":{"stdout":"READY"}},
            "client":{"command":["sh","-c","echo client >> actions"],"deps":["web"]}
        },
        "deps":["client","web"],
        "discovery_command":["sh","-c","echo discover >> actions; echo cases/a"],
        "teardown":[["sh","-c","echo done >> actions"]]
    }));
    let plan = p.text(&["plan", "cases"]);
    assert!(plan.contains("Services: web "));
    assert_eq!(
        fs::read_to_string(p.0.join("actions")).unwrap(),
        "discover\n"
    );
    fs::remove_file(p.0.join("actions")).unwrap();
    p.text(&["run", "cases"]);
    assert_eq!(
        fs::read_to_string(p.0.join("actions")).unwrap(),
        "service\nclient\ndiscover\ncase\ndone\n"
    );
}

#[test]
fn invalid_rule_graphs_fail_before_hooks() {
    let p = Project::new();
    for (rules, why) in [
        (
            json!({"a":{"command":["true"],"deps":["b"]},"b":{"command":["true"],"deps":["a"]}}),
            "a -> b -> a",
        ),
        (
            json!({"a":{"command":["true"],"deps":["missing"]}}),
            "unknown rule",
        ),
        (json!({"a":{"command":[]}}), "requires a program"),
        (
            json!({"a":{"command":["true"],"timeout":0}}),
            "positive timeout",
        ),
        (
            json!({"a":{"command":["true"],"outputs":["x"]},"b":{"command":["true"],"outputs":["x"]}}),
            "both declare output",
        ),
        (
            json!({"a":{"command":["true"],"outputs":["out"]},"b":{"command":["true"],"outputs":["./out/test"]}}),
            "overlapping outputs",
        ),
        (
            json!({"a":{"command":["true"],"outputs":["out"]},"b":{"command":["true"],"outputs":["bin/../out"]}}),
            "both declare output",
        ),
        (
            json!({"a":{"command":["true"],"ready":{"stdout":""}}}),
            "readiness line",
        ),
    ] {
        p.config(json!({"protocol":"command","command":["true"],"rules":rules,"setup":[["touch","ran"]]}));
        let out = p.call(&["run", "cases"], 1);
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(why),
            "{out:?}"
        );
        assert!(!p.0.join("ran").exists());
    }
}

#[test]
fn failed_prerequisites_stop_dependents_and_still_clean_up() {
    let p = Project::new();
    for (rule, why) in [
        (
            json!({"command":["touch","bad"],"inputs":["missing"]}),
            "missing input",
        ),
        (
            json!({"command":["true"],"outputs":["missing"]}),
            "missing output",
        ),
        (json!({"command":["false"]}), "rule first failed"),
        (json!({"command":["sleep","30"],"timeout":1}), "timed out"),
    ] {
        p.config(json!({"protocol":"command","command":["touch","bad"],
            "rules":{"first":rule,"next":{"deps":["first"],"command":["touch","bad"]}},
            "deps":["next"],"teardown":[["touch","done"]],"discovery_command":["touch","bad"]}));
        let out = p.call(&["run", "cases"], 1);
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(why),
            "{out:?}"
        );
        assert!(!p.0.join("bad").exists());
        fs::remove_file(p.0.join("done")).unwrap();
    }
}

#[test]
fn standalone_build_does_not_need_a_driver_or_discovery() {
    let p = Project::new();
    p.config(json!({
        "rules":{"generate":{"command":["sh","-c","echo \"$PROFILE\" > cases/program"],"outputs":["cases/program"]}},
        "profiles":{"ci":{"env":{"PROFILE":"exit 0"}}}
    }));
    p.text(&["build", "--profile", "ci", "generate"]);
    assert_eq!(
        fs::read_to_string(p.0.join("cases/program")).unwrap(),
        "exit 0\n"
    );
    assert!(String::from_utf8_lossy(&p.call(&["run", "cases"], 1).stderr).contains("--runtime"));
    p.text(&["run", "cases", "--runtime", "sh"]);
    p.call(&["build", "unknown"], 1);
    p.call(&["build", "--list"], 1);
}

#[test]
fn rules_overlap_and_release_slots_as_soon_as_dependencies_finish() {
    let p = Project::new();
    // A wave-based scheduler deadlocks here. B needs A's successor to start.
    p.config(json!({"jobs":1,"timeout":5,"rules":{
        "a":{"command":["sh","-ec","touch a; until test -f b; do sleep .02; done; touch complete"]},
        "b":{"command":["sh","-ec","touch b; until test -f c; do sleep .02; done"]},
        "c":{"deps":["a"],"command":["sh","-ec","test -f complete; touch c"]},
        "all":{"deps":["c","b","a"]}
    }}));
    p.text(&["build", "all", "-j", "2"]);
    assert!(p.0.join("c").is_file());
    p.call(&["build", "all", "--rule-jobs", "0"], 1);
}

#[test]
fn rule_jobs_bound_parallelism_and_failure_cancels_siblings() {
    let p = Project::new();
    let exclusive = json!({"command":["sh","-ec","mkdir lock; sleep .1; rmdir lock"]});
    p.config(json!({"rules":{"a":exclusive,"b":exclusive}}));
    p.text(&["build", "a", "b", "-j", "2", "--rule-jobs", "1"]);
    p.config(json!({"command":["true"],"protocol":"command","deps":["all"],
        "teardown":[["touch","cleaned"]],"rules":{
        "slow":{"command":["sh","-ec","touch started; sleep 10; touch bad"]},
        "fail":{"command":["sh","-ec","until test -f started; do sleep .02; done; exit 5"],"timeout":4},
        "all":{"deps":["slow","fail"],"command":["touch","bad"]}
    }}));
    let start = std::time::Instant::now();
    let output = p.call(&["run", "cases", "--rule-jobs", "2"], 1);
    assert!(String::from_utf8_lossy(&output.stderr).contains("rule fail failed"));
    assert!(start.elapsed().as_secs() < 8);
    assert!(p.0.join("cleaned").exists());
    assert!(!p.0.join("bad").exists());
}

#[test]
fn incremental_rules_track_direct_and_transitive_sources_and_outputs() {
    let p = Project::new();
    p.write("cases/a file.src", "a");
    p.write("first", "x");
    p.write("second", "y");
    let compile = |name: &str| {
        json!({
            "deps":["common"],"inputs":[name],"outputs":[format!("out/{name}")],
            "command":["sh","-ec",r#"echo "$1" >> built; out=$2; cat "$1" > "$out"; shift 2; cat "$@" >> "$out""#,"sh","{input}","{output}","{deps}"]
        })
    };
    p.config(json!({"rule_jobs":1,"rules":{
        "library":{"srcs":["cases/**/*.src"]},
        "common":{"deps":["library"]},
        "first":compile("first"),"second":compile("second"),
        "all":{"deps":["first","second"]}
    }}));
    let build = |expected: &str| {
        p.text(&["build", "all"]);
        assert_eq!(fs::read_to_string(p.0.join("built")).unwrap(), expected);
        p.write("built", "");
    };
    let both = "first\nsecond\n";
    build(both);
    build("");
    assert_eq!(fs::read_to_string(p.0.join("out/first")).unwrap(), "xa");
    p.write("first", "z");
    build("first\n");
    p.write("cases/a file.src", "b");
    build(both);
    p.write("cases/b.src", "c");
    build(both);
    assert_eq!(fs::read_to_string(p.0.join("out/first")).unwrap(), "zbc");
    fs::remove_file(p.0.join("cases/b.src")).unwrap();
    build(both);
    p.write("out/second", "zz");
    build("second\n");
    fs::remove_file(p.0.join("out/first")).unwrap();
    build("first\n");
    p.text(&["build", "--rebuild", "all"]);
    assert_eq!(fs::read_to_string(p.0.join("built")).unwrap(), both);
}

#[test]
fn successful_checks_cache_but_failures_and_volatile_dependencies_do_not() {
    let p = Project::new();
    let rule = |v: &str, cmd: &str| {
        p.config(json!({"env":{"V":v},"rules":{
        "check":{"inputs":["cases"],"cache":true,"command":["sh","-ec",cmd]},
        "volatile":{"inputs":["cases"],"outputs":["value"],"cache":false,"command":["touch","value"]},
        "child":{"deps":["volatile"],"cache":true,"command":["sh","-c","echo c >> actions"]}
    }}))
    };
    let cmd = "echo $V >> actions; test ! -e fail";
    rule("a", cmd);
    p.text(&["build", "check"]);
    p.text(&["build", "check"]);
    p.write("fail", "");
    p.call(&["build", "check", "--rebuild"], 1);
    fs::remove_file(p.0.join("fail")).unwrap();
    p.text(&["build", "check"]);
    rule("b", cmd);
    p.text(&["build", "check"]);
    rule("b", "echo changed >> actions");
    p.text(&["build", "check"]);
    p.write("cases/nested", "x");
    p.text(&["build", "check"]);
    for _ in 0..2 {
        p.text(&["build", "child"]);
    }
    assert_eq!(
        fs::read_to_string(p.0.join("actions")).unwrap(),
        "a\na\na\nb\nchanged\nchanged\nc\nc\n"
    );
}

#[test]
fn invalid_or_empty_source_groups_do_not_launch_a_command() {
    let p = Project::new();
    for rule in [
        json!({}),
        json!({"srcs":["["]}),
        json!({"srcs":["cases/**/*.missing"]}),
        json!({"inputs":["cases"],"outputs":["bad"]}),
        json!({"command":["touch","bad","{input}"]}),
        json!({"command":["touch","bad"],"cache":true,"ready":{"stdout":"x"}}),
    ] {
        p.config(json!({"rules":{"dep":rule,"all":{"command":["touch","bad"],"deps":["dep"]}}}));
        p.call(&["build", "all"], 1);
        assert!(!p.0.join("bad").exists());
    }
}

#[test]
fn rule_stamps_track_declared_environment_and_forward_generated_files() {
    let p = Project::new();
    p.config(json!({"rules":{
        "generate":{"env_inputs":["MODE"],"command":["sh","-ec","echo \"$MODE\" > 'generated file'"],
                    "cache":true,"outputs":["generated file"]},
        "bundle":{"deps":["generate"]},
        "copy":{"deps":["bundle"],"command":["cp","{deps}","{output}"],"outputs":["out/copy"]}
    }}));
    for (mode, hits) in [("one", 0), ("one", 2), ("two", 0)] {
        let out = Command::new(env!("CARGO_BIN_EXE_testrunner"))
            .args(["build", "copy"])
            .env("MODE", mode)
            .current_dir(&p.0)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stderr)
                .matches("up to date")
                .count(),
            hits
        );
        assert_eq!(
            fs::read_to_string(p.0.join("out/copy")).unwrap().trim(),
            mode
        );
    }
}

#[test]
fn foreach_expands_once_per_file_and_explains_partial_rebuilds() {
    let p = Project::new();
    p.write("cases/a file.src", "1");
    p.write("cases/b.src", "2");
    p.config(json!({"rules":{
        "compile":{"foreach":true,"srcs":["cases/*.src"],"outputs":["out/{stem}.bin"],"command":["cp","{input}","{output}"]},
        "bundle":{"deps":["compile"],"outputs":["bundle"],"command":["sh","-ec","cat \"$@\" > bundle","sh","{deps}"]}
    }}));
    let plan = p.text(&["build", "bundle", "--list"]);
    assert!(plan.contains("out/a file.bin") && plan.contains("out/b.bin"));
    assert!(!p.0.join("out").exists());
    let build = || String::from_utf8(p.call(&["build", "--explain", "bundle"], 0).stderr).unwrap();
    assert!(build().contains("no saved result"));
    assert_eq!(build().matches("up to date").count(), 3);
    p.write("cases/b.src", "3");
    let changed = build();
    assert!(
        changed.contains("inputs changed") && changed.contains("dependency changed"),
        "{changed}"
    );
    assert_eq!(changed.matches("up to date").count(), 1);
    assert_eq!(fs::read_to_string(p.0.join("bundle")).unwrap(), "13");
    p.write("bundle", "changed");
    assert!(build().contains("output changed"));
    fs::remove_file(p.0.join("bundle")).unwrap();
    assert!(build().contains("missing output"));
    fs::remove_file(p.0.join("cases/b.src")).unwrap();
    let preview = p.text(&["clean", "bundle", "--list"]);
    assert!(preview.contains("out/b.bin"));
    assert!(p.0.join("bundle").exists());
    p.text(&["clean", "bundle"]);
    for file in ["out/b.bin", "out/a file.bin", "bundle"] {
        assert!(!p.0.join(file).exists());
    }
    assert!(p.0.join("cases/a file.src").exists());
    assert_eq!(p.text(&["clean"]), "");
}

#[test]
fn copy_and_symlink_actions_select_platform_and_preserve_sources() {
    let p = Project::new();
    p.write("cases/a file.src", "one");
    p.config(json!({"rules":{
        "stage":{"foreach":true,"srcs":["cases/*.src"],"outputs":["assets/{name}"],
                 "select":{(std::env::consts::OS):{"action":"copy"},"default":{"command":["false"]}}},
        "link":{"action":"symlink","inputs":["cases/a file.src"],"outputs":["out/alias"]},
        "all":{"deps":["stage","link"]}
    }}));
    p.text(&["build", "all"]);
    assert!(p.0.join("out/alias").is_symlink());
    p.write("cases/a file.src", "two");
    p.text(&["build", "all"]);
    for file in ["assets/a file.src", "out/alias"] {
        assert_eq!(fs::read_to_string(p.0.join(file)).unwrap(), "two");
    }
    p.write("assets/a file.src", "user changes");
    p.call(&["build", "all"], 1);
    p.text(&["clean"]);
    assert_eq!(
        fs::read_to_string(p.0.join("assets/a file.src")).unwrap(),
        "user changes"
    );
    assert!(fs::symlink_metadata(p.0.join("out/alias")).is_err());
    assert_eq!(
        fs::read_to_string(p.0.join("cases/a file.src")).unwrap(),
        "two"
    );
    p.call(&["build", "stage"], 1);
}

#[test]
fn clean_keeps_preexisting_outputs_modified_trees_and_linked_ancestors() {
    let p = Project::new();
    p.write("before", "mine");
    p.config(json!({"rules":{
        "make":{"command":["sh","-ec","mkdir -p generated; touch generated/test path/item fresh before"],"outputs":["generated","path/item","fresh","before"]},
        "other":{"command":["touch","other"],"outputs":["other"]}
    }}));
    p.text(&["build", "make", "other"]);
    p.write("generated/extra", "new");
    fs::rename(p.0.join("path"), p.0.join("elsewhere")).unwrap();
    std::os::unix::fs::symlink("elsewhere", p.0.join("path")).unwrap();
    p.text(&["clean", "make"]);
    for file in [
        "before",
        "generated/test",
        "generated/extra",
        "elsewhere/item",
        "other",
    ] {
        assert!(p.0.join(file).exists(), "{file}");
    }
    assert!(!p.0.join("fresh").exists());
    p.text(&["clean"]);
    assert!(!p.0.join("other").exists());
}

#[test]
fn bad_platform_or_overlapping_foreach_outputs_fail_before_setup() {
    let p = Project::new();
    p.write("cases/a.foo", "a");
    p.write("cases/a.bar", "b");
    for rule in [
        json!({"select":{"no-such-platform":{"command":["true"]}}}),
        json!({"action":"copy","inputs":["cases/a.foo"],"outputs":["out"],"command":["false"]}),
        json!({"foreach":true,"srcs":["cases/*"],"action":"copy","outputs":["out/{stem}"]}),
        json!({"foreach":true,"inputs":["cases/a.foo"],"command":["true"],"outputs":["out/{typo}"]}),
    ] {
        p.config(json!({"setup":[["touch","started"]],"command":["true"],"protocol":"command","rules":{"compile":rule}}));
        p.call(&["run", "cases"], 1);
        assert!(!p.0.join("started").exists());
    }
}

#[test]
fn rebuilding_does_not_adopt_files_added_to_generated_directories() {
    let p = Project::new();
    p.config(
        json!({"rules":{"assets":{"inputs":["cases"],"outputs":["assets"],
        "command":["sh","-ec","mkdir -p assets; touch assets/generated"]}}}),
    );
    p.text(&["build", "assets"]);
    p.write("assets/notes", "keep");
    p.text(&["build", "assets", "--rebuild"]);
    p.text(&["clean", "assets"]);
    assert_eq!(
        fs::read_to_string(p.0.join("assets/notes")).unwrap(),
        "keep"
    );
}
