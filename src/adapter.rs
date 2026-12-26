//! Per-case commands and ordered JSONL batches share the scheduler, process
//! supervision, journaling and reports with the persistent Vybe pool.
use crate::model::{TestExecution, TestResult};
use crate::project::{Project, Protocol};
use crate::run::{self, Mode, Outcome};
use crate::schedule::{Lease, Schedule};
use rayon::prelude::*;
use std::io::BufReader;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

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

fn decode(path: &Path, bytes: &[u8]) -> Result<(TestResult, String), String> {
    let row: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|e| format!("invalid JSONL: {e}"))?;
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
    Ok((result, message.text().trim_end().to_owned()))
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
        let mut cmd = self
            .config
            .command_for(&self.config.command, &files, "{files}");
        let mut child = match crate::safety::spawn(cmd.stdin(Stdio::null()).stdout(Stdio::piped()))
        {
            Ok(child) => child,
            Err(error) => {
                for lease in leases {
                    (self.start)(lease.path(), 0);
                    self.record(
                        lease,
                        Outcome {
                            result: TestResult::Error,
                            message: error.to_string(),
                            duration_ms: 0,
                        },
                        results,
                    );
                }
                return;
            }
        };
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let (tx, rx) = mpsc::sync_channel(4);
        std::thread::spawn(move || {
            while let Ok(Some(chunk)) = crate::output::read_event(&mut reader) {
                if tx.send(chunk).is_err() {
                    break;
                }
            }
        });
        for lease in leases {
            let start = Instant::now();
            (self.start)(lease.path(), child.id());
            let mut line = Vec::new();
            let mut warned = false;
            let row = loop {
                let elapsed = start.elapsed();
                if elapsed >= self.timeout {
                    break Err((
                        TestResult::Timeout,
                        format!("timeout after {}s", self.timeout.as_secs()),
                    ));
                }
                if !warned && elapsed >= crate::pool::SLOW_AFTER {
                    (self.slow)(lease.path(), elapsed.as_secs());
                    warned = true;
                }
                let wait = if warned {
                    self.timeout
                } else {
                    self.timeout.min(crate::pool::SLOW_AFTER)
                };
                match rx.recv_timeout(wait.saturating_sub(elapsed)) {
                    Ok(chunk) => {
                        if line.len() + chunk.bytes.len() > MAX_RECORD {
                            break Err((TestResult::Error, "JSONL record too large".into()));
                        }
                        line.extend(chunk.bytes);
                        if chunk.end_of_line {
                            break decode(lease.path(), &line).map_err(|e| (TestResult::Error, e));
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        break Err((
                            TestResult::Error,
                            child.memory_failure().unwrap_or_else(|| {
                                "worker exited before a complete JSONL result".into()
                            }),
                        ));
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                }
            };
            let broken = row.is_err();
            let (result, message) = row.unwrap_or_else(|e| e);
            if broken {
                let _ = child.kill();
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
            // Dropping unconsumed leases requeues just the unreported tail.
            if broken {
                return;
            }
        }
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
    pool.install(|| {
        (0..threads)
            .into_par_iter()
            .map(|_| {
                let mut results = Vec::new();
                while let Some(lease) = schedule.lease() {
                    if config.protocol == Protocol::Command {
                        let path = lease.path();
                        let cmd = config.command_for(&config.command, &[path], "{file}");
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
                            run::execute(cmd, Mode::Run, timeout, &on_slow, 0, &on_start)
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
