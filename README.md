# testrunner

Run external programs with a bounded worker pool, per-case deadlines, saved logs
and JSON reports. This Rust package has no project-specific dependencies. Build
the Vybe workspace member with `cargo build -p testrunner --release`, or copy
`Cargo.toml`, `Cargo.lock`, `src/` and `tests/` outside the workspace and run
`cargo test --locked` and `cargo build --release --locked`. Put the resulting
`testrunner` on PATH. Build the selected project driver separately.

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
* `vybe` takes only the executable in `command` and uses the existing persistent
  worker protocol. The original extraction, runtime comparison and debugger
  instructions below apply to Vybe.

CLI settings such as `-j`, `--timeout` (seconds), `--memory-limit-mb`,
`--tests` and `--results` override project defaults. Use `--save` for text logs,
`summary` and `dashboard`, or `--json` for timestamped reports and comparisons.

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

## Vybe workflows

Two costs, both removed:

- **Rebuilds.** `languages/*/tests` is ~6,000 Rust files / 1.18M lines. Touching
  one compiler line recompiled all of it before a single test ran. Extracted
  tests are `.go` / `.py` / `.php` files — nothing to recompile. This crate
  links nothing from Vybe, so it never rebuilds either.
- **No instrumentation.** `cargo test` cannot give you the step debugger. A
  standalone file can: `vybex -g tests/go/json_marshal/marshal_bool_true.go`.

And one capability gained: the same file runs on the *real* language runtime, so
an expectation written against Vybe's behaviour can be checked against Go's.

## Build

From the repo root:

```sh
cargo build --bin vybex          # the binary under test
cargo build --bin testrunner     # → target/debug/testrunner
```

It is a normal workspace member, but with **zero Vybe dependencies** — that is
what keeps it out of the 20-crate relink, not any workspace trickery. Measured:
after touching `crates/vybe_compiler/src/bundle.rs`, `cargo build --bin
testrunner` finishes in **0.70 s** with nothing recompiled.

## Extract

```sh
# one module
./target/debug/testrunner extract \
    languages/go/tests/go/test_json_marshal.rs

# a whole language
./target/debug/testrunner extract languages/go/tests/go/*.rs
```

Writes `tests/<language>/<category>/<case>.<ext>` — one test per file, category
from the Rust module name. Extraction is additive: the `.rs` suites are never
touched.

Every case is round-tripped (decode → re-escape → compare) before it is written,
because Go and C sources arrive as escaped Rust literals with backtick struct
tags nested inside them, and a bad unescape corrupts a program silently.

Cases whose printed lines can't be paired to an expectation 1:1 — loops,
`Printf`, mismatched counts — are **reported, not guessed**, and emitted without
assertions.

## Run

```sh
# a directory, warm workers (default)
./target/debug/testrunner run tests/go

# one file — this is the `cargo test <name>` replacement
./target/debug/testrunner run \
    tests/go/json_marshal/marshal_bool_true.go

# against the real Go toolchain instead of vybex
./target/debug/testrunner run tests/go --runtime "go run"

# a fresh process per test — use to prove warm mode isn't leaking state
./target/debug/testrunner run tests/go --cold
```

```sh
# a live per-suite table instead of cargo-shaped output
./target/debug/testrunner run go python wast --progress
```

Output is `cargo test` shaped by default — `test <slug> ... ok` per line, a
failures block, then a `test result:` summary — so it greps and diffs. Four
states, four words:

```
test go/json_marshal/marshal_bool_true ... ok
test go/json_marshal/marshal_map_order  ... FAILED
warning: go/loops/infinite_range still running after 10s
test go/loops/infinite_range            ... TIMEOUT
```

`TIMEOUT` is its own verdict: a hang never produced an answer to be wrong. The
`warning:` is not a verdict — the test is still running and may still pass — and
fires **once**, at 10 s. The deadline is **60 s** (`--timeout`), after which the
worker is killed and replaced while the others keep draining.

A target may be a whole suite (`tests/go`, or just `go`), one category
(`tests/go/json_marshal`) or a single file — and you may pass several, across
languages. Prefer a category: a suite is minutes, a category is seconds. On a
terminal `ok` is green and `FAILED` red (orange for a timeout); piped, there are
no escapes.

Read a saved log back with `testrunner summary <target>` — failures grouped by
`lang/category`, worst first, with a timeout column when a run had any. It takes
`php`, `tests/php`, `tests.php`, `php/bcmath` or a path, and with no exact match
merges every log with that prefix (so `summary php` covers the php categories
you saved), naming the files it merged.

`--help` lists the rest (`-j`, `--timeout`, `--results`, `--vybex`, `--verbose`).

`-j` sets one shared worker pool; `--suites N` limits concurrently active suites
(default three). Admission is rolling: finishing one suite starts the next,
without waiting for the other active suites. A stuck test holds only its own
worker until its deadline. Starts, warnings, results and saved logs are handled
by a separate bounded reporting thread, not by worker-side file writes.

Workers default to twelve active processes (`-j N` overrides), with a 512 MiB per-worker memory watchdog on
macOS/Linux (`--memory-limit-mb N`, 0 disables). Output retention is bounded;
Unix worker groups are cleaned up on timeout, memory failure, and interruption.
`--save` also writes an active-test JSONL journal with periodic disk commits,
so an interrupted process names unfinished tests and child PIDs. Add
`--durable-journal` to sync every start before dispatch when diagnosing hard resets. For freeze
investigation, use `--cold -j 1 --timeout 5 --memory-limit-mb 256` on one category
first. See [containment limitations](../../documentation/testrunner.md#44-containment-and-freeze-diagnosis).

`--json` writes `results/testrunner/run_<stamp>.json` and diffs it against the
previous run **of the same runtime**, naming regressions and newly-passing
tests; runs over different test sets compare only their overlap. It is opt-in —
a report per run buried `results/` in files nobody opened, and the diff needs
`--json` on the baseline run too.

`--save` writes the plain test log to `results/testrunner/saved/<target>.txt`
with `/` turned into `.` (`tests/php` → `tests.php.txt`), never coloured, for the
same stats scripts that read `<lang>.tests.txt`. **One file per target** —
`run tests/go tests/js --save` writes two logs, each with its own summary — and
**written as tests land**, so you can `tail -f` a long run. Works under
`--progress` too: the terminal shows the table, the file gets the cargo log.

## Running one file by hand

The point of extraction — no runner involved, full instrumentation:

```sh
./target/debug/vybex tests/go/json_marshal/marshal_bool_true.go
./target/debug/vybex -g          tests/go/json_marshal/marshal_bool_true.go  # step debugger
./target/debug/vybex --dump-ast  tests/go/json_marshal/marshal_bool_true.go
./target/debug/vybex -t          tests/go/json_marshal/marshal_bool_true.go  # bytecode trace
go run tests/go/json_marshal/marshal_bool_true.go                            # real Go
```

A test's verdict is its **exit code** — zero passes. That is the one mechanism
every target language and every foreign runtime shares (C, COBOL and Fortran
have no exceptions, but all can exit non-zero), and it is immune to the
`[vybex] Project …` banner that compilation prints on stdout.

## Warm mode

`vybex --worker` boots a VM once and runs one program per stdin line, resetting
between each. Roughly 90% of a `vybex <file>` invocation is VM setup — an empty
program costs 0.204s against 0.019s of process spawn — so paying it once per
worker instead of once per test is worth ~5× per test.

It is not a test feature: it is a warm execution host that happens to have the
runner as its first consumer.

```sh
printf 'a.go\nb.py\n' | ./target/debug/vybex --worker
##vybe-ready
...program output...
##vybe-result	ok
```

`--cold` exists so the two paths can be compared; they must agree on every
verdict, or the reset is leaking.

## Harnesses

`harness/<language>/check.<ext>` — real source in the language under test, the
way test262's `assert.js` is JavaScript. Edit `harness/go/check.go` with Go
tools; it is spliced into each emitted test at extraction time.

It prints its own `FAIL: want [...] got [...]` **before** failing. That is not
decoration: testecma relies on the thrown exception's message and 1,692 of its
2,158 failures come back as `RuntimeError: [object]`, saying nothing at all.

## Status

| language | extracted | passing under vybex |
|---|---|---|
| go | 6,393 | 5,634 (88.1%) |

Other languages need an emitter in `src/emit/` plus a `harness/<lang>/check.*`.
The `#[test] fn` suites (php, js, vb, pascal, python, java, cobol, ruby) also
need a second extractor shape — today only the `*_cases!` macro form is parsed.
