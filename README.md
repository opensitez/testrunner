# testrunner

Install one executable and run tests in any trusted project with a
`testrunner.json`. Each project supplies its own driver. The runner handles
discovery, scheduling, deadlines, diagnostics and regression reports.

## Install

Use a Rust toolchain with edition 2024 support. From this repository run

```sh
cargo test --locked
cargo install --path . --locked
testrunner --version
```

Ensure Cargo's bin directory is on PATH. If another installation exists,
check `type -a testrunner` to see which one your shell selects. Build the
driver in each project separately. No project sources are needed to build
or install this runner.

## Choose a project

From a trusted checkout, `run` searches upward for the nearest `testrunner.json`.
Use `--config FILE` to select another one. Treat configs as executable code,
including during discovery. Commands, suite paths and report directories are
relative to the config directory. A positional target can be a suite alias, an
existing path relative to your calling directory, or a path under `tests`.
When no config exists the original Vybe defaults apply.

| Project directory | Example |
| --- | --- |
| Vybe | `testrunner run go --json` |
| Webcore | `testrunner run css/css-color --list` |
| Webcore | `testrunner run replay --json --save` |
| JS Engine | `testrunner run language/expressions --json` |

Use `wpt` or `test262` for the corresponding full tree. Webcore delegates
discovery and execution to release wcdriver with XML enabled. JS Engine uses
the release test262_parse example, reporting one verdict per file across
its modes. Each project defines the executable path in its own config.

See [named execution profiles](PROFILES.md) for selecting a driver or suite setup with `--profile NAME`.

## Add any program

```json
{
  "protocol": "command",
  "command": ["python3", "check.py", "{file}"],
  "tests": "cases",
  "suites": {"quick": "cases/small"},
  "extensions": ["txt", "csv"],
  "exclude": ["fixture", ".cache"],
  "env": {"LANG": "C"},
  "jobs": 2,
  "timeout": 60,
  "memory_limit_mb": 512,
  "results": "results/testrunner"
}
```

Run `testrunner run quick --list` to inspect discovery, then
`testrunner run quick --json`. Arguments are passed directly as an array
without a shell. Placeholders occupy a complete argument. Omit one to append
the input at the end. Discovery walks the selected directory recursively,
filtering extensions and excluding names containing the listed strings.
A direct file bypasses filters. Optional `"discovery_command": ["driver",
"--list", "{target}"]` replaces the walk with a program that prints one
UTF-8 test path per line and exits successfully. Each discovery invocation
uses the configured timeout and paths are limited to 1 MiB each. Paths are
sorted and deduplicated. The report uses IDs relative to the test root while
the driver receives the discovered paths unchanged.

* `command` starts a process per case. Exit zero passes.
* `jsonl` runs batches using e.g. `"command": ["driver", "--json", "{files}"]`.
  Set `batch_size` from 1 to 4096 (default 32), or use `--cold` for one case.
  Flush one newline-terminated JSON object per input in order to stdout,
  e.g. `{"path":"cases/a.txt","result":"PASS"}`. Send diagnostics to stderr.
  The path must match the input. Results include PASS, FAIL, ERROR, SKIP,
  NOTEST and TIMEOUT. Each record can use up to 16 MiB, with 64 KiB retained
  for diagnostics. A crash, timeout or malformed response marks the current
  case and requeues the unanswered tail. A reported failure keeps the batch
  running. IDs include parent directories, extension, query and fragment.
* `worker` keeps one process per active job and sends one path at a time
  through stdin. See [persistent workers](#persistent-workers).
* `vybe` takes only the executable in `command` and uses the existing persistent
  worker protocol. Use `--runtime "go run"` for an external runtime or
  `--vybex PATH` to select a specific build.

CLI settings such as `-j`, `--timeout` (seconds), `--memory-limit-mb`,
`--tests` and `--results` override project defaults. Use `--save` for text logs,
`summary` and `dashboard`, or `--json` for timestamped reports and comparisons.

## Persistent workers

Use `worker` for a driver that can handle multiple independent tests in a
single process. The command receives its literal arguments. Omit file
placeholders and `batch_size`. A project can configure this as a profile
over a batch driver by setting `batch_size` to `null`.

```json
{
  "protocol": "worker",
  "command": ["target/release/wcdriver", "--worker", "--xml", "--wpt-root", "data/wpt/wpt", "--fail-on-error"],
  "discovery_command": ["target/release/wcdriver", "run", "--list", "--xml", "{target}"],
  "tests": "data/wpt/wpt",
  "jobs": 4,
  "timeout": 60
}
```

1. Initialize the driver and flush the line `READY` on stdout.
2. Read one UTF-8 path from stdin. Lines end in LF, optionally preceded by CR.
   A path must be nonempty, at most 1 MiB and contain no CR, LF or NUL.
3. Execute the test in isolation. Flush one line of JSON to stdout using
   the same result format as `jsonl`. For example, a request for `spec/a.html`
   can return `{"path":"spec/a.html","result":"PASS"}`. Log to stderr.
4. Repeat from step 2 until EOF. Exit promptly when stdin closes.

The first test's deadline includes waiting for readiness. Each subsequent
test gets its own deadline. A failing assertion keeps the process alive.
Timeouts, crashes, panics, broken pipes and invalid responses retire the
worker. The next case gets a replacement. A case is never retried after
dispatch. Use `--cold` for one process per test with the same protocol.

## Decode another application's results

An existing executable can keep its stdout format and exit codes. Add
`result_adapter` to a `command` config. Both programs run in the project
directory with the configured environment. The decoder argv is literal and
receives no extra arguments. The decoder can read a sidecar file named for
the input path, or inspect both captured streams. Keep sidecars per case when
running concurrently.

Try this in a new directory with Python 3 and `testrunner` on PATH.
Create `testrunner.json` with the following content.

```json
{
  "protocol": "command",
  "command": ["python3", "-c", "import sys; print(open(sys.argv[1]).read().strip()); sys.exit(7)", "{file}"],
  "result_adapter": ["python3", "decode.py"],
  "extensions": ["case"],
  "tests": "cases",
  "timeout": 15
}
```

Save the following decoder as `decode.py`.

```python
import json
import sys

request = json.load(sys.stdin)
if request["version"] != 1:
    sys.exit("Unsupported request version")
passed = (request["exit_code"] == 7
          and not request["stdout_truncated"]
          and request["stdout"].strip() == "OK")
print(json.dumps({
    "version": 1,
    "result": "PASS" if passed else "FAIL",
    "message": "" if passed else "Expected OK and exit code 7"
}))
```

```sh
mkdir cases
echo OK > cases/success.case
testrunner run cases --json
```

The version 1 request is one JSON object on stdin followed by EOF.

```json
{"version":1,"path":"cases/success.case","success":false,"exit_code":7,"duration_ms":14,"stdout":"OK\n","stderr":"","stdout_truncated":false,"stderr_truncated":false}
```

`exit_code` is null for termination without an exit code. Each stream retains
its first 64 KiB, decodes invalid UTF-8 with replacement characters and reports
truncation independently. The decoder must exit zero and print one UTF-8 JSON
object of at most 64 KiB containing exactly `version` (1), `result` (PASS,
FAIL, SKIP, TIMEOUT or ERROR) and an optional string `message`. Diagnostics
belong on stderr. Invalid responses and decoder failures count as errors.
The two processes share one deadline. Timeouts and memory violations are
runner verdicts and cannot be overridden by the decoder. For programs that
need persistent state or batched inputs, implement discovery and JSONL instead.

## Run and compare

```sh
testrunner run quick --list
testrunner run quick -j 4 --timeout 30 --progress --save --json
testrunner summary quick
testrunner dashboard
```

The examples use the `quick` alias from the Python configuration above.
Specify `--config path/to/testrunner.json` to select a project explicitly.
Pass the same profile to all commands when using a profile.

- Use `-j N` for a shared pool of workers and `--suites N` to limit the
  number of suites in progress. Each finished suite frees a slot for another.
- Use `--save` to stream one log per target under `results/testrunner/saved`.
  An active-test journal records paths and child process IDs. Add
  `--durable-journal` to sync each start to disk before dispatch.
- Use `--json` for a timestamped report and a comparison with the previous
  report for the same runtime. Only overlapping test IDs are compared.
- Use `--cold` to run each case in a fresh process. A timed-out or crashed
  worker can be replaced without discarding the remaining cases.

The default deadline is 60 seconds per case. On macOS and Linux the default
per-worker memory budget is 512 MiB. A sampled memory watchdog can miss brief
spikes. Unix workers run in separate process groups for cleanup on timeout
and interruption. Only use drivers and configurations you trust.

## Project drivers

| Project | Build in the project checkout | Example selection |
| --- | --- | --- |
| Vybe | `cargo build --release --bin vybex` | `testrunner run go/json_marshal --save` |
| WebCore | `cargo build --release -p wcdriver` | `testrunner run css/css-color --json` |
| JS Engine | `cargo build --release --example test262_parse` | `testrunner run language/expressions/addition --json` |

The WebCore driver must support `run --list` for discovery. Its WPT checkout
lives at `data/wpt/wpt`. JS Engine uses the Test262 checkout at
`../data/ecma/test262`. Project configs stay with those checkouts.

### Vybe compatibility

The `vybe` protocol uses `vybex --worker` for repeated execution. Use
`--cold` to compare with a fresh process or run a file under a reference
runtime with `testrunner run tests/go/json_marshal --runtime "go run"`.
The dashboard shows individual saved targets until a full Vybe suite is
saved. It then uses full suites to avoid counting categories twice. Use
`summary` for a specific category at any time.

The legacy language harness sources in `harness/` are retained for reference.
The current CLI runs existing tests and has no extraction step.
