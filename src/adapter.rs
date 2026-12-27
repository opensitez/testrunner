//! Per-case commands, JSONL batches and persistent workers share the scheduler, process
//! supervision, journaling and reports.
mod multiplex;
use crate::bazel_proto as proto;
use crate::model::{TestExecution, TestResult};
use crate::project::{BazelFormat, Project, Protocol};
use crate::run::{self, Mode, Outcome};
use crate::schedule::{Lease, Schedule};
use rayon::prelude::*;
use std::io::{self, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use wait_timeout::ChildExt;

type Note<'a> = dyn Fn(&TestExecution) + Sync + 'a;
type Start<'a> = dyn Fn(&Path, u32) + Sync + 'a;
type Slow<'a> = dyn Fn(&Path, u64) + Sync + 'a;

struct Session<'a> {
    config: &'a Project,
    timeout: Duration,
    note: &'a Note<'a>,
    start: &'a Start<'a>,
    slow: &'a Slow<'a>,
}

// A driver may include thousands of subtests. Bound a single record separately
// from diagnostics, and reject truncated output rather than parsing a prefix.
const MAX_RECORD: usize = 16 * 1024 * 1024;

struct Reply {
    result: TestResult,
    message: String,
    retire: bool,
}

fn decode(path: &Path, bytes: &[u8]) -> Result<Reply, String> {
    let row: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|e| format!("invalid JSONL: {e}"))?;
    decode_row(path, bytes, &row)
}

fn decode_row(path: &Path, bytes: &[u8], row: &serde_json::Value) -> Result<Reply, String> {
    let actual = row["path"].as_str().ok_or("missing path in JSONL")?;
    if Path::new(actual).as_os_str() != path.as_os_str() {
        return Err(format!(
            "unexpected JSONL result for {actual} (expected {})",
            path.display()
        ));
    }
    let status = row["result"].as_str().ok_or("missing result in JSONL")?;
    let result = match status {
        "PASS" => TestResult::Pass,
        "FAIL" => TestResult::Fail,
        "SKIP" | "NOTEST" => TestResult::Skip,
        "TIMEOUT" => TestResult::Timeout,
        "ERROR" | "CRASH" | "PANIC" | "MISSING" | "HOLLOW" | "SCRIPT-UNSUPPORTED" => {
            TestResult::Error
        }
        _ => return Err(format!("unknown JSONL result {status}")),
    };
    let mut message = crate::output::BoundedOutput::new();
    if result != TestResult::Pass {
        message.push(bytes);
    }
    Ok(Reply {
        result,
        message: message.text().trim_end().to_owned(),
        retire: matches!(status, "PANIC" | "CRASH" | "TIMEOUT")
            || match row.get("retire") {
                None => false,
                Some(flag) => flag.as_bool().ok_or("invalid retire flag")?,
            },
    })
}

/// Singleplex uses ID zero. Multiplex jobs use distinct positive IDs.
fn request(
    format: BazelFormat,
    id: i32,
    arguments: &[impl AsRef<str> + serde::Serialize],
) -> Vec<u8> {
    if format == BazelFormat::Proto {
        let mut body = Vec::new();
        for arg in arguments {
            proto::string(&mut body, 1, arg.as_ref());
        }
        proto::int32(&mut body, 3, id);
        return proto::frame(&body);
    }
    let mut bytes = serde_json::to_vec(&serde_json::json!({
        "arguments": arguments, "requestId": id, "inputs": []
    }))
    .unwrap();
    bytes.push(b'\n');
    bytes
}

#[derive(serde::Deserialize, Default, Debug)]
#[serde(default, rename_all = "camelCase")]
struct WorkResponse {
    request_id: i32,
    exit_code: i32,
    output: String,
    was_cancelled: bool,
}

fn response(format: BazelFormat, bytes: &[u8]) -> Result<WorkResponse, String> {
    let reply = decode_response(format, bytes)?;
    if reply.request_id != 0 {
        return Err(format!(
            "unexpected Bazel requestId {} (expected 0)",
            reply.request_id
        ));
    }
    Ok(reply)
}

fn decode_response(format: BazelFormat, bytes: &[u8]) -> Result<WorkResponse, String> {
    let reply = parse_response(format, bytes)?;
    if reply.was_cancelled {
        return Err("worker cancelled a request".into());
    }
    Ok(reply)
}

fn parse_response(format: BazelFormat, bytes: &[u8]) -> Result<WorkResponse, String> {
    let reply: WorkResponse = match format {
        BazelFormat::Json => {
            if bytes.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
                return Err("expected Bazel WorkResponse object".into());
            }
            serde_json::from_slice(bytes).map_err(|e| format!("invalid Bazel WorkResponse: {e}"))?
        }
        BazelFormat::Proto => {
            use proto::Field::*;
            let mut reply = WorkResponse::default();
            let mut input = bytes;
            while let Some(field) = proto::next(&mut input).map_err(|e| e.to_string())? {
                match field {
                    Varint(1, code) => reply.exit_code = code as i32,
                    Bytes(2, text) => {
                        reply.output = std::str::from_utf8(text)
                            .map_err(|_| "invalid UTF-8 in WorkResponse.output")?
                            .to_owned()
                    }
                    Varint(3, id) => reply.request_id = id as i32,
                    Varint(4, cancelled) => reply.was_cancelled = cancelled != 0,
                    _ => {}
                }
            }
            reply
        }
    };
    Ok(reply)
}

impl WorkResponse {
    fn verdict(self, path: &Path) -> Result<Reply, String> {
        let bytes = self.output.as_bytes();
        if bytes.len() > MAX_RECORD {
            return Err("Bazel output too large".into());
        }
        // Ordinary workers can emit arbitrary diagnostics. Our drivers preserve
        // the complete READY verdict in output, including the retirement flag.
        if self.output.trim_start().starts_with('{')
            && let Ok(row) = serde_json::from_slice::<serde_json::Value>(bytes)
            && row.get("path").is_some()
            && row.get("result").is_some()
        {
            let reply = decode_row(path, bytes, &row)?;
            let success = matches!(reply.result, TestResult::Pass | TestResult::Skip);
            if success != (self.exit_code == 0) {
                return Err("Bazel exitCode disagrees with test verdict".into());
            }
            return Ok(reply);
        }
        let mut message = crate::output::BoundedOutput::new();
        if self.exit_code != 0 {
            message.push(format!("worker exited with code {}: ", self.exit_code).as_bytes());
            message.push(bytes);
        }
        Ok(Reply {
            result: if self.exit_code == 0 {
                TestResult::Pass
            } else {
                TestResult::Fail
            },
            message: message.text().trim_end().to_owned(),
            retire: false,
        })
    }
}

impl Session<'_> {
    fn record(&self, lease: Lease, out: Outcome, results: &mut Vec<TestExecution>) {
        let path = lease.path().to_owned();
        // Preserve the complete relative path, extension and URL variant.
        // Two nested suites can otherwise have identical final components.
        let language = self.config.command[0]
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("command")
            .to_owned();
        let identity = self.config.identity(&path);
        let text = identity.to_string_lossy();
        let suffix = text.find(['?', '#']).unwrap_or(text.len());
        let base = Path::new(&text[..suffix]);
        let category = base
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map_or_else(|| ".".to_owned(), |p| p.display().to_string());
        let name = format!(
            "{}{}",
            base.file_name().unwrap_or_default().to_string_lossy(),
            &text[suffix..]
        );
        let execution = TestExecution {
            path,
            language,
            category,
            name,
            result: out.result,
            message: out.message,
            duration_ms: out.duration_ms,
        };
        (self.note)(&execution);
        results.push(execution);
        lease.complete();
    }

    fn batch(&self, leases: Vec<Lease>, results: &mut Vec<TestExecution>) {
        let files: Vec<_> = leases.iter().map(Lease::path).collect();
        let cmd = self
            .config
            .command_for(&self.config.command, &files, "{files}");
        let mut driver = match Driver::spawn(cmd, self.config) {
            Ok(driver) => driver,
            Err(error) => {
                for lease in leases {
                    self.spawn_error(lease, &error, results);
                }
                return;
            }
        };
        for lease in leases {
            // Dropping unconsumed leases requeues just the unreported tail.
            if !self.execute(&mut driver, lease, results) {
                return;
            }
        }
    }

    fn spawn_error(&self, lease: Lease, error: &io::Error, results: &mut Vec<TestExecution>) {
        (self.start)(lease.path(), 0);
        self.record(
            lease,
            Outcome {
                result: TestResult::Error,
                message: format!("starting {}: {error}", self.config.command[0]),
                duration_ms: 0,
            },
            results,
        );
    }

    // One supervisor per process. Multiplex workers reserve up to the
    // configured width and account for every outstanding lease on failure.
    fn worker(
        &self,
        schedule: &Arc<Schedule>,
        cold: bool,
        spares: &std::sync::Mutex<Vec<Driver>>,
        results: &mut Vec<TestExecution>,
    ) {
        let mut current: Option<Driver> = None;
        let mut replacement = false;
        while let Some(lease) = schedule.lease() {
            // A driver may have exited while its lane was idle.
            if let Some(driver) = &mut current
                && !matches!(driver.child.try_wait(), Ok(None))
            {
                current = None;
            }
            if current.is_none() && replacement && !cold {
                while let Some(mut driver) = spares.lock().unwrap().pop() {
                    if matches!(driver.child.try_wait(), Ok(None)) {
                        current = Some(driver);
                        break;
                    }
                }
            }
            if current.is_none() {
                let cmd = self
                    .config
                    .command_for(&self.config.command, &[], "{files}");
                match Driver::spawn(cmd, self.config) {
                    Ok(worker) => current = Some(worker),
                    Err(error) => {
                        self.spawn_error(lease, &error, results);
                        continue;
                    }
                }
            }
            replacement = true;
            if schedule.is_cancelled() {
                lease.retry();
                break;
            }
            let driver = current.as_mut().unwrap();
            let keep = if self.config.worker_width() > 1
                || (self.config.worker_cancellation && driver.bazel.is_some())
            {
                self.multiplex(driver, schedule, lease, cold, results)
            } else {
                self.execute(driver, lease, results)
            };
            if !keep {
                current = None;
            } else if cold {
                current.take().unwrap().finish();
            }
        }
        if let Some(driver) = current {
            driver.finish();
        }
    }

    fn execute(&self, driver: &mut Driver, lease: Lease, results: &mut Vec<TestExecution>) -> bool {
        let start = Instant::now();
        (self.start)(lease.path(), driver.child.id());
        let reply = driver.exchange(lease.path(), start, self.timeout, self.slow);
        let (result, message, keep) = match reply {
            Ok(row) => (
                row.result,
                row.message,
                driver.input.is_none() || !row.retire,
            ),
            Err((result, message)) => (result, message, false),
        };
        if !keep {
            let _ = driver.child.kill();
            let _ = driver.child.wait();
        }
        self.record(
            lease,
            Outcome {
                result,
                message,
                duration_ms: start.elapsed().as_millis(),
            },
            results,
        );
        keep
    }
}

struct Driver {
    child: crate::safety::Child,
    input: Option<mpsc::SyncSender<Vec<u8>>>,
    output: mpsc::Receiver<io::Result<(crate::output::OutputEvent, Duration)>>,
    bazel: Option<BazelFormat>,
    bazel_args: Option<Vec<String>>,
    needs_ready: bool,
    next_id: i32,
}

type Failure = (TestResult, String);

impl Driver {
    fn spawn(mut cmd: Command, config: &Project) -> io::Result<Self> {
        let persistent = config.protocol.persistent();
        let bazel = (config.protocol == Protocol::Bazel).then(|| config.bazel_format());
        let stdin = if persistent {
            Stdio::piped()
        } else {
            Stdio::null()
        };
        let needs_ready =
            config.protocol == Protocol::Ready || (bazel.is_some() && config.bazel_ready);
        let width = config.worker_width();
        if persistent {
            // A nested runner can inherit its parent's pool size. The driver
            // must use the framing selected by this runner, even at width one.
            if width > 1 {
                cmd.env("TESTRUNNER_WORKER_CONCURRENCY", width.to_string());
            } else {
                cmd.env_remove("TESTRUNNER_WORKER_CONCURRENCY");
            }
        }
        let boot = Instant::now();
        let mut child = crate::safety::spawn(cmd.stdin(stdin).stdout(Stdio::piped()))?;
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let (tx, output) = mpsc::sync_channel(4);
        std::thread::Builder::new().spawn(move || {
            // A spare can sit idle after boot. Timestamp the signal at
            // receipt so that its idle time never enters the startup metric.
            let mut startup = needs_ready;
            loop {
                let event = if bazel == Some(BazelFormat::Proto) {
                    proto::read(&mut reader, MAX_RECORD + 1024).map(|frame| {
                        frame.map(|bytes| crate::output::OutputEvent {
                            bytes,
                            end_of_line: true,
                        })
                    })
                } else {
                    crate::output::read_event(&mut reader)
                };
                let chunk = match event {
                    Ok(Some(chunk)) => chunk,
                    Ok(None) => break,
                    Err(error) => {
                        let _ = tx.send(Err(error));
                        break;
                    }
                };
                let elapsed = if startup && chunk.end_of_line {
                    startup = false;
                    boot.elapsed()
                } else {
                    Duration::ZERO
                };
                if tx.send(Ok((chunk, elapsed))).is_err() {
                    break;
                }
            }
        })?;
        // A stalled worker must not block its supervisor on a full stdin pipe.
        let input = if let Some(mut pipe) = child.stdin.take() {
            let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(2 * width);
            std::thread::Builder::new().spawn(move || {
                for request in rx {
                    if pipe.write_all(&request).and_then(|_| pipe.flush()).is_err() {
                        break;
                    }
                }
            })?;
            Some(tx)
        } else {
            None
        };
        let driver = Self {
            child,
            input,
            output,
            bazel,
            bazel_args: config.bazel_args.clone(),
            needs_ready,
            next_id: if width == 1 { 0 } else { 2 },
        };
        if let Some(format) = bazel
            && driver.needs_ready
        {
            driver
                .enqueue(request(
                    format,
                    i32::from(width > 1),
                    &["--testrunner", "ready"],
                ))
                .map_err(|(_, msg)| io::Error::new(io::ErrorKind::BrokenPipe, msg))?;
        }
        Ok(driver)
    }

    fn exchange(
        &mut self,
        path: &Path,
        start: Instant,
        timeout: Duration,
        slow: &Slow<'_>,
    ) -> Result<Reply, Failure> {
        if self.input.is_some() && !self.needs_ready {
            self.send(path)?;
        }
        let mut line = Vec::new();
        let mut warned = false;
        loop {
            let elapsed = start.elapsed();
            if elapsed >= timeout {
                let phase = if self.needs_ready {
                    " waiting for READY"
                } else {
                    ""
                };
                return Err((
                    TestResult::Timeout,
                    format!("timeout after {}s{phase}", timeout.as_secs()),
                ));
            }
            if !warned && elapsed >= crate::pool::SLOW_AFTER {
                slow(path, elapsed.as_secs());
                warned = true;
            }
            let limit = if warned {
                timeout
            } else {
                timeout.min(crate::pool::SLOW_AFTER)
            };
            match self.output.recv_timeout(limit.saturating_sub(elapsed)) {
                Ok(Err(e)) => {
                    return Err((TestResult::Error, format!("invalid worker frame: {e}")));
                }
                Ok(Ok((chunk, ready_elapsed))) => {
                    let max = if self.needs_ready && self.bazel.is_none() {
                        b"READY\r\n".len()
                    } else if self.bazel.is_some() {
                        // Escaping a full-sized JSON verdict can double its length.
                        2 * MAX_RECORD + 1024
                    } else {
                        MAX_RECORD
                    };
                    if line.len() + chunk.bytes.len() > max {
                        let msg = if self.needs_ready {
                            "expected READY from worker"
                        } else {
                            "JSONL record too large"
                        };
                        return Err((TestResult::Error, msg.into()));
                    }
                    line.extend(chunk.bytes);
                    if !chunk.end_of_line {
                        continue;
                    }
                    if let Some(format) = self.bazel {
                        let response =
                            response(format, &line).map_err(|e| (TestResult::Error, e))?;
                        if !self.needs_ready {
                            return response.verdict(path).map_err(|e| (TestResult::Error, e));
                        }
                        if response.exit_code != 0 || response.output != "READY" {
                            return Err((
                                TestResult::Error,
                                "expected READY from Bazel startup probe".into(),
                            ));
                        }
                    } else if !self.needs_ready {
                        return decode(path, &line).map_err(|e| (TestResult::Error, e));
                    } else if line != b"READY\n" && line != b"READY\r\n" {
                        return Err((TestResult::Error, "expected READY from worker".into()));
                    }
                    crate::bench::ready(ready_elapsed);
                    self.needs_ready = false;
                    line.clear();
                    self.send(path)?;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err((
                        TestResult::Error,
                        self.child.memory_failure().unwrap_or_else(|| {
                            if self.needs_ready {
                                "worker exited before READY".into()
                            } else {
                                "worker exited before a complete result".into()
                            }
                        }),
                    ));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
            }
        }
    }

    fn send(&self, path: &Path) -> Result<(), Failure> {
        self.send_id(path, 0)
    }

    fn send_id(&self, path: &Path, id: i32) -> Result<(), Failure> {
        let path = path.to_str().expect("validated worker path");
        if let Some(format) = self.bazel {
            if let Some(template) = &self.bazel_args {
                let args: Vec<_> = template.iter().map(|s| s.replace("{file}", path)).collect();
                return self.enqueue(request(format, id, &args));
            }
            self.enqueue(request(format, id, &[path]))
        } else if id != 0 {
            let mut bytes =
                serde_json::to_vec(&serde_json::json!({"requestId":id,"path":path})).unwrap();
            bytes.push(b'\n');
            self.enqueue(bytes)
        } else {
            self.enqueue(format!("{path}\n").into_bytes())
        }
    }

    fn enqueue(&self, bytes: Vec<u8>) -> Result<(), Failure> {
        self.input
            .as_ref()
            .unwrap()
            .try_send(bytes)
            .map_err(|_| (TestResult::Error, "worker input closed or blocked".into()))
    }

    fn finish(mut self) {
        // EOF lets a cooperative driver exit cleanly. Child::drop still
        // terminates the process group if it ignores shutdown.
        self.input.take();
        let _ = self.child.wait_timeout(Duration::from_millis(500));
    }
}

pub fn run(
    config: &Project,
    schedule: Arc<Schedule>,
    threads: usize,
    timeout: u64,
    cold: bool,
    note: &Note<'_>,
    slow: &Slow<'_>,
    start: &Start<'_>,
) -> Vec<TestExecution> {
    let session = Session {
        config,
        timeout: Duration::from_secs(timeout),
        note,
        slow,
        start,
    };
    let batch_size = if cold {
        1
    } else {
        config.batch_size.unwrap_or(32)
    };
    let Ok(pool) = rayon::ThreadPoolBuilder::new().num_threads(threads).build() else {
        schedule.cancel();
        return Vec::new();
    };
    let spares = crate::pool::reserve(config, cold, threads, schedule.total(), || {
        let cmd = config.command_for(&config.command, &[], "{files}");
        Driver::spawn(cmd, config).ok()
    });
    pool.install(|| {
        (0..threads)
            .into_par_iter()
            .map(|_| {
                let mut results = Vec::new();
                if config.protocol.persistent() {
                    session.worker(&schedule, cold, &spares, &mut results);
                    return results;
                }
                while let Some(lease) = schedule.lease() {
                    if config.protocol == Protocol::Command {
                        let path = lease.path();
                        let (cmd, mode, expected) = match &config.test_params {
                            None => (
                                config.command_for(&config.command, &[path], "{file}"),
                                Mode::Run,
                                0,
                            ),
                            Some(params) => match params.prepare(config, path) {
                                Ok(settings) => settings,
                                Err(error) => {
                                    start(path, 0);
                                    session.record(
                                        lease,
                                        Outcome {
                                            result: TestResult::Error,
                                            message: format!("test parameters: {error:#}"),
                                            duration_ms: 0,
                                        },
                                        &mut results,
                                    );
                                    continue;
                                }
                            },
                        };
                        let on_start = |pid| start(path, pid);
                        let on_slow = |secs| slow(path, secs);
                        let out = if let Some(argv) = &config.result_adapter {
                            crate::result_adapter::run(
                                config,
                                argv,
                                path,
                                cmd,
                                session.timeout,
                                &on_start,
                                &on_slow,
                            )
                        } else {
                            let mode = if config.result_format == crate::project::ResultFormat::Tap
                            {
                                Mode::Tap
                            } else {
                                mode
                            };
                            run::execute(cmd, mode, timeout, &on_slow, expected, &on_start)
                        };
                        session.record(lease, out, &mut results);
                    } else {
                        let mut leases = vec![lease];
                        while leases.len() < batch_size {
                            let Some(next) = schedule.try_lease() else {
                                break;
                            };
                            leases.push(next);
                        }
                        session.batch(leases, &mut results);
                    }
                }
                results
            })
            .collect::<Vec<_>>()
            .into_iter()
            .flatten()
            .collect()
    })
}

#[cfg(test)]
mod bazel_tests {
    use super::*;
    #[test]
    fn singleplex_replies_are_validated() {
        let response = |bytes: &[u8]| super::response(BazelFormat::Json, bytes);
        for bytes in [
            r#"{"requestId":5}"#,
            r#"{"wasCancelled":true}"#,
            "READY",
            "[]",
            r#"{"exitCode":"0"}"#,
            r#"{"output":false}"#,
        ] {
            assert!(response(bytes.as_bytes()).is_err(), "{bytes}");
        }
        let path = Path::new("abc");
        let verdict = |bytes: &[u8]| response(bytes).unwrap().verdict(path);
        assert_eq!(verdict(b"{}").unwrap().result, TestResult::Pass);
        let failure = verdict(br#"{"exitCode":1,"output":"bad input"}"#).unwrap();
        assert_eq!(failure.result, TestResult::Fail);
        assert!(failure.message.contains("bad input"));
        for status in [
            "PASS", "SKIP", "NOTEST", "FAIL", "ERROR", "PANIC", "TIMEOUT",
        ] {
            let success = matches!(status, "PASS" | "SKIP" | "NOTEST");
            let record =
                serde_json::json!({"path":"abc","result":status,"subtests":[{"name":"details"}]});
            let mut reply = WorkResponse {
                exit_code: i32::from(!success),
                output: record.to_string(),
                ..Default::default()
            };
            assert!(
                response(&serde_json::to_vec(&serde_json::json!({"output":reply.output})).unwrap())
                    .unwrap()
                    .verdict(Path::new("different"))
                    .is_err()
            );
            reply.exit_code = i32::from(success);
            assert!(reply.verdict(path).is_err());
            let actual = WorkResponse {
                exit_code: i32::from(!success),
                output: record.to_string(),
                ..Default::default()
            }
            .verdict(path)
            .unwrap();
            let expected = decode(path, record.to_string().as_bytes()).unwrap();
            assert_eq!(
                (actual.result, actual.message, actual.retire),
                (expected.result, expected.message, expected.retire)
            );
        }
    }
}

#[cfg(test)]
mod protobuf_tests {
    use super::*;
    #[test]
    fn singleplex_protobuf_default_fields_and_diagnostics() {
        let decode = |bytes: &[u8]| response(BazelFormat::Proto, bytes);
        let path = Path::new("a b");
        assert_eq!(request(BazelFormat::Proto, 0, &["a b"]), b"\x05\x0a\x03a b");
        assert_eq!(
            decode(b"").unwrap().verdict(path).unwrap().result,
            TestResult::Pass
        );
        let failure = decode(b"\x08\x01\x12\x03a\nb")
            .unwrap()
            .verdict(path)
            .unwrap();
        assert_eq!(failure.result, TestResult::Fail);
        assert!(failure.message.contains("a\nb"));
        assert!(decode(b"\x18\x01").is_err());
        assert!(decode(b"\x20\x01").is_err());
        assert!(decode(b"\x12\x01\xff").is_err());
    }
}
