//! One external result decoder per command, sharing the case's deadline.
use crate::{model::TestResult, output::MAX_RETAINED_OUTPUT, project::Project, run::Outcome};
use serde::Deserialize;
use std::{
    io::{self, Read, Write},
    path::Path,
    process::{Command, ExitStatus, Stdio},
    sync::mpsc::{self, Receiver},
    time::{Duration, Instant},
};
use wait_timeout::ChildExt;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Response {
    version: u32,
    result: String,
    #[serde(default)]
    message: String,
}

struct Stream {
    bytes: Vec<u8>,
    truncated: bool,
}

impl Stream {
    fn read(mut pipe: impl Read) -> io::Result<Self> {
        let mut bytes = Vec::new();
        pipe.by_ref()
            .take(MAX_RETAINED_OUTPUT as u64)
            .read_to_end(&mut bytes)?;
        // Keep draining even when the diagnostic prefix is full.
        let truncated = io::copy(&mut pipe, &mut io::sink())? != 0;
        Ok(Self { bytes, truncated })
    }

    fn text(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.bytes)
    }
}

struct Capture {
    status: ExitStatus,
    stdout: Stream,
    stderr: Stream,
}

struct Case<'a> {
    started: Instant,
    limit: Duration,
    slow: &'a dyn Fn(u64),
    warned: bool,
}

impl Case<'_> {
    fn outcome(&self, result: TestResult, message: impl Into<String>) -> Outcome {
        Outcome {
            result,
            message: message.into(),
            duration_ms: self.started.elapsed().as_millis(),
        }
    }

    fn error(&self, message: impl std::fmt::Display) -> Outcome {
        self.outcome(TestResult::Error, format!("result adapter: {message}"))
    }

    fn timeout(&self) -> Outcome {
        self.outcome(
            TestResult::Timeout,
            format!(
                "command and result adapter exceeded {}s",
                self.limit.as_secs()
            ),
        )
    }

    fn remaining(&self) -> Result<Duration, Outcome> {
        self.limit
            .checked_sub(self.started.elapsed())
            .ok_or_else(|| self.timeout())
    }

    fn pipe<T: Send + 'static>(
        &self,
        action: impl FnOnce() -> io::Result<T> + Send + 'static,
    ) -> Result<Receiver<io::Result<T>>, Outcome> {
        let (tx, rx) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .spawn(move || {
                let _ = tx.send(action());
            })
            .map_err(|e| self.error(e))?;
        Ok(rx)
    }

    fn receive<T>(&self, rx: Receiver<io::Result<T>>) -> Result<T, Outcome> {
        rx.recv_timeout(self.remaining()?)
            .map_err(|e| match e {
                mpsc::RecvTimeoutError::Timeout => self.timeout(),
                mpsc::RecvTimeoutError::Disconnected => self.error("pipe thread stopped"),
            })?
            .map_err(|e| self.error(e))
    }

    fn capture(
        &mut self,
        mut cmd: Command,
        input: Option<Vec<u8>>,
        start: &dyn Fn(u32),
    ) -> Result<Capture, Outcome> {
        self.remaining()?;
        cmd.stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let mut child = crate::safety::spawn(&mut cmd)
            .map_err(|e| self.error(format!("{:?}: {e}", cmd.get_program())))?;
        start(child.id());
        let out = child.stdout.take().unwrap();
        let err = child.stderr.take().unwrap();
        let stdout = self.pipe(move || Stream::read(out))?;
        let stderr = self.pipe(move || Stream::read(err))?;
        // The decoder can fill its output before reading stdin, or never read
        // at all. Never block the deadline thread on a pipe or a join.
        let writer = if let Some(input) = input {
            let mut stdin = child.stdin.take().unwrap();
            Some(self.pipe(move || stdin.write_all(&input))?)
        } else {
            None
        };
        let status = loop {
            let mut wait = self.remaining()?;
            if !self.warned {
                let elapsed = self.started.elapsed();
                if elapsed >= crate::pool::SLOW_AFTER {
                    (self.slow)(elapsed.as_secs());
                    self.warned = true;
                } else {
                    wait = wait.min(crate::pool::SLOW_AFTER - elapsed);
                }
            }
            if let Some(status) = child.wait_timeout(wait).map_err(|e| self.error(e))? {
                break status;
            }
        };
        if let Some(message) = child.memory_failure() {
            return Err(self.error(message));
        }
        drop(child); // Reap remaining group members before waiting for EOF.
        let stdout = self.receive(stdout)?;
        let stderr = self.receive(stderr)?;
        if let Some(writer) = writer {
            if !status.success() {
                return Err(self.error(format!("decoder exited with {status}: {}", stderr.text())));
            }
            self.receive(writer)?;
        }
        Ok(Capture {
            status,
            stdout,
            stderr,
        })
    }

    fn evaluate(
        &mut self,
        config: &Project,
        argv: &[String],
        path: &Path,
        cmd: Command,
        start: &dyn Fn(u32),
    ) -> Result<Outcome, Outcome> {
        let guest = self.capture(cmd, None, start)?;
        let mut request = serde_json::to_vec(&serde_json::json!({
            "version": 1, "path": path.to_string_lossy(), "success": guest.status.success(),
            "exit_code": guest.status.code(), "duration_ms": self.started.elapsed().as_millis(),
            "stdout": guest.stdout.text(), "stderr": guest.stderr.text(),
            "stdout_truncated": guest.stdout.truncated, "stderr_truncated": guest.stderr.truncated
        }))
        .map_err(|e| self.error(e))?;
        request.push(b'\n');
        let mut decoder = Command::new(&argv[0]);
        decoder.args(&argv[1..]).envs(&config.env);
        let output = self.capture(decoder, Some(request), &|_| {})?;
        if output.stdout.truncated {
            return Err(self.error("response exceeds 64 KiB"));
        }
        let reply: Response = serde_json::from_slice(&output.stdout.bytes)
            .map_err(|e| self.error(format!("invalid response: {e}. {}", output.stderr.text())))?;
        if reply.version != 1 {
            return Err(self.error(format!("unsupported version {}", reply.version)));
        }
        let result = match reply.result.as_str() {
            "PASS" => TestResult::Pass,
            "FAIL" => TestResult::Fail,
            "SKIP" => TestResult::Skip,
            "TIMEOUT" => TestResult::Timeout,
            "ERROR" => TestResult::Error,
            _ => return Err(self.error("unknown result")),
        };
        Ok(self.outcome(result, reply.message))
    }
}

pub fn run(
    config: &Project,
    argv: &[String],
    path: &Path,
    cmd: Command,
    limit: Duration,
    start: &dyn Fn(u32),
    slow: &dyn Fn(u64),
) -> Outcome {
    let mut case = Case {
        started: Instant::now(),
        limit,
        slow,
        warned: false,
    };
    case.evaluate(config, argv, path, cmd, start)
        .unwrap_or_else(|error| error)
}
