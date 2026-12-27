//! Process-per-case command execution and bounded output collection.
use crate::model::TestResult;
#[cfg(test)]
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use wait_timeout::ChildExt;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Run,
    RunFail,
    Tap,
}

pub struct Outcome {
    pub result: TestResult,
    pub message: String,
    pub duration_ms: u128,
}

pub(crate) fn execute(
    mut cmd: Command,
    mode: Mode,
    timeout_secs: u64,
    slow: &dyn Fn(u64),
    want_exit: i32,
    start: &dyn Fn(u32),
) -> Outcome {
    let started = Instant::now();
    // Empty stdin, never the terminal's. A test that reads stdin must see EOF
    // and finish; inheriting fd 0 makes it block on a human who isn't there,
    // and the verdict becomes "timeout" on a machine and "passes" on a laptop
    // where someone hit return. Measured on COBOL `ACCEPT`: `< /dev/null` exits
    // 0 immediately, inherited it never returns.
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match crate::safety::spawn(&mut cmd) {
        Ok(child) => child,
        Err(e) => {
            return Outcome {
                result: TestResult::Error,
                message: format!("spawn failed: {e}"),
                duration_ms: started.elapsed().as_millis(),
            };
        }
    };
    start(child.id());

    // Drain both pipes on their own threads BEFORE waiting. A pipe holds only
    // ~64KB. A driver can write far more, so a parent
    // that waits first deadlocks against a child blocked on write — which is
    // exactly how every compile-mode test turned into a 30s timeout.
    let out_reader = child.stdout.take().map(|s| {
        std::thread::spawn(move || {
            if mode == Mode::Tap {
                crate::tap::read(s)
            } else {
                (TestResult::Pass, drain(s))
            }
        })
    });
    let err_reader = child
        .stderr
        .take()
        .map(|s| std::thread::spawn(move || drain(s)));

    // Wait in slices rather than one blocking call, so a test that is still
    // running can say so. The warm pool does the same with `recv_timeout`; the
    // cold and foreign paths need it MORE, because `go run`/`node` hanging
    // gives no other signal at all.
    let deadline = Duration::from_secs(timeout_secs);
    let mut warned = false;
    let status = loop {
        let elapsed = started.elapsed();
        let Some(remaining) = deadline.checked_sub(elapsed) else {
            let _ = child.kill();
            let _ = child.wait();
            return Outcome {
                result: TestResult::Timeout,
                message: format!("timeout after {timeout_secs}s"),
                duration_ms: started.elapsed().as_millis(),
            };
        };
        let wait = if warned {
            remaining
        } else {
            remaining.min(
                crate::pool::SLOW_AFTER
                    .saturating_sub(elapsed)
                    .max(Duration::from_millis(1)),
            )
        };
        match child.wait_timeout(wait) {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if started.elapsed() < deadline {
                    slow(crate::pool::SLOW_AFTER.as_secs());
                    warned = true;
                }
            }
            Err(e) => {
                let _ = child.kill();
                return Outcome {
                    result: TestResult::Error,
                    message: format!("wait failed: {e}"),
                    duration_ms: started.elapsed().as_millis(),
                };
            }
        }
    };

    // Descendants may inherit output pipes. Terminate the isolated group even
    // when its leader exited, before joining pipe readers.
    let _ = child.kill();

    let (tap, mut text) = out_reader
        .and_then(|reader| reader.join().ok())
        .unwrap_or_else(|| (TestResult::Error, "could not read command output".into()));
    let stderr = err_reader
        .and_then(|reader| reader.join().ok())
        .unwrap_or_default();
    if let Some(message) = child.memory_failure() {
        return Outcome {
            result: TestResult::Error,
            message,
            duration_ms: started.elapsed().as_millis(),
        };
    }
    if mode == Mode::Tap {
        let result = if status.code().is_none() {
            TestResult::Error
        } else if !status.success() && tap != TestResult::Error {
            TestResult::Fail
        } else {
            tap
        };
        if !matches!(result, TestResult::Pass | TestResult::Skip) {
            text.push_str(&format!(" ({status})\n{stderr}"));
        }
        return Outcome {
            result,
            message: text,
            duration_ms: started.elapsed().as_millis(),
        };
    }
    text.push_str(&stderr);
    let clean = status.code().unwrap_or(-1) == want_exit;
    let pass = if matches!(mode, Mode::RunFail) {
        status.code().is_some_and(|code| code != 0)
    } else {
        clean
    };
    Outcome {
        result: if pass {
            TestResult::Pass
        } else {
            TestResult::Fail
        },
        message: if pass {
            String::new()
        } else {
            failure_line(&text)
        },
        duration_ms: started.elapsed().as_millis(),
    }
}

fn drain<R: std::io::Read>(mut stream: R) -> String {
    // Keep draining after the diagnostic budget is exhausted, otherwise a
    // verbose guest blocks on its output pipe instead of reaching its verdict.
    let mut retained = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => {
                let keep = n.min((64 * 1024usize).saturating_sub(retained.len()));
                retained.extend_from_slice(&buffer[..keep]);
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&retained).into_owned()
}

/// The first line that explains a failure. The harness prints its own
/// `FAIL: want [...] got [...]`, which is the useful one when present;
/// otherwise fall back to the runtime's own error line.
pub fn failure_line(output: &str) -> String {
    output
        .lines()
        .find(|l| l.trim_start().starts_with("FAIL: "))
        .or_else(|| {
            output
                .lines()
                .find(|l| l.contains("rror") || l.contains("panic:"))
        })
        .unwrap_or("(no output)")
        .trim()
        .chars()
        .take(200)
        .collect()
}

// In-process executor for testing the scheduler and progress callbacks.
#[cfg(test)]
fn run_each_scheduled(
    schedule: std::sync::Arc<crate::schedule::Schedule>,
    threads: usize,
    exec: impl Fn(&Path, Mode) -> Outcome + Sync,
    note: impl Fn(&crate::model::TestExecution) + Sync,
) -> Vec<crate::model::TestExecution> {
    use rayon::prelude::*;
    if threads == 0 {
        schedule.cancel();
        return Vec::new();
    }
    let pool = match rayon::ThreadPoolBuilder::new().num_threads(threads).build() {
        Ok(pool) => pool,
        Err(_) => {
            schedule.cancel();
            return Vec::new();
        }
    };
    pool.install(|| {
        (0..threads)
            .into_par_iter()
            .map(|_| {
                let mut results = Vec::new();
                while let Some(lease) = schedule.lease() {
                    let file = lease.path();
                    let outcome = exec(file, Mode::Run);
                    let (language, category, name) = crate::model::identify(file);
                    let execution = crate::model::TestExecution {
                        path: file.to_owned(),
                        language,
                        category,
                        name,
                        result: outcome.result,
                        message: outcome.message,
                        duration_ms: outcome.duration_ms,
                    };
                    note(&execution);
                    results.push(execution);
                    lease.complete();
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
mod tests {
    use super::*;

    #[test]
    fn scheduled_cold_workers_roll_suites_while_first_case_is_blocked() {
        use crate::schedule::Schedule;
        use std::sync::{Arc, Mutex, mpsc};
        let schedule = Arc::new(Schedule::new(
            vec![
                vec![PathBuf::from("A")],
                vec![PathBuf::from("B")],
                vec![PathBuf::from("C")],
            ],
            2,
        ));
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let started_rx = Mutex::new(started_rx);
        let release_rx = Mutex::new(release_rx);
        let reported = Mutex::new(Vec::new());
        let copy = schedule.clone();
        let results = run_each_scheduled(
            schedule.clone(),
            2,
            |path, _| {
                match path.to_str().unwrap() {
                    "A" => {
                        started_tx.send(()).unwrap();
                        release_rx
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(2))
                            .unwrap();
                    }
                    "B" => started_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(2))
                        .unwrap(),
                    "C" => {
                        assert_eq!(reported.lock().unwrap().as_slice(), &[PathBuf::from("B")]);
                        release_tx.send(()).unwrap();
                    }
                    _ => unreachable!(),
                }
                Outcome {
                    result: TestResult::Pass,
                    message: String::new(),
                    duration_ms: 0,
                }
            },
            |execution| {
                // This callback must precede completion's admission of C.
                if execution.path == Path::new("B") {
                    assert!(!copy.is_complete());
                }
                reported.lock().unwrap().push(execution.path.clone());
            },
        );
        assert_eq!(results.len(), 3);
        assert!(schedule.is_complete());
    }

    #[test]
    fn scheduled_cold_worker_panic_cancels_waiters_and_is_not_a_pass() {
        use std::sync::Arc;
        let schedule = Arc::new(crate::schedule::Schedule::new(
            vec![vec![PathBuf::from("panic")], vec![PathBuf::from("never")]],
            1,
        ));
        let copy = schedule.clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_each_scheduled(copy, 2, |_, _| panic!("synthetic executor panic"), |_| {});
        }));
        assert!(result.is_err());
        assert!(schedule.is_cancelled());
        assert!(!schedule.is_complete());
    }

    #[test]
    fn output_capture_is_bounded_but_drains_to_eof() {
        let bytes = vec![b'x'; 2 * 1024 * 1024];
        let mut input = std::io::Cursor::new(bytes);
        let text = drain(&mut input);
        assert_eq!(text.len(), 64 * 1024);
        assert_eq!(input.position(), 2 * 1024 * 1024);
    }

    #[cfg(unix)]
    #[test]
    fn descendant_output_pipe_cannot_hold_up_a_completed_test() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 20 & exit 0"]);
        let started = Instant::now();
        let result = execute(command, Mode::Run, 2, &|_| {}, 0, &|_| {});
        assert!(
            matches!(result.result, TestResult::Pass),
            "{}",
            result.message
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[cfg(unix)]
    #[test]
    fn cold_timeout_kills_the_group_and_returns() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 20 & wait"]);
        let started = Instant::now();
        let result = execute(command, Mode::Run, 1, &|_| {}, 0, &|_| {});
        assert!(matches!(result.result, TestResult::Timeout));
        assert!(started.elapsed() < Duration::from_secs(3));
    }
}
