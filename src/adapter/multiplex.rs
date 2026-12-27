//! One supervisor owns the process and its outstanding leases. Never wait
//! for suite admission while a response could free an admission slot.
use super::*;
use std::collections::BTreeMap;

struct Pending {
    lease: Lease,
    start: Instant,
    warned: bool,
    cancelling: Option<Instant>,
}

type Jobs = BTreeMap<i32, Pending>;

impl Session<'_> {
    fn begin(&self, driver: &mut Driver, jobs: &mut Jobs, lease: Lease) {
        let id = driver.next_id;
        if id != 0 {
            driver.next_id = id.checked_add(1).unwrap_or(2);
        }
        let start = Instant::now();
        (self.start)(lease.path(), driver.child.id());
        jobs.insert(
            id,
            Pending {
                lease,
                start,
                warned: false,
                cancelling: None,
            },
        );
    }

    fn finish_job(
        &self,
        job: Pending,
        result: TestResult,
        message: String,
        results: &mut Vec<TestExecution>,
    ) {
        self.record(
            job.lease,
            Outcome {
                result,
                message,
                duration_ms: job.start.elapsed().as_millis(),
            },
            results,
        );
    }

    pub(super) fn multiplex(
        &self,
        driver: &mut Driver,
        schedule: &Arc<Schedule>,
        lease: Lease,
        cold: bool,
        results: &mut Vec<TestExecution>,
    ) -> bool {
        let mut jobs = Jobs::new();
        self.begin(driver, &mut jobs, lease);
        let capacity = if cold { 1 } else { self.config.worker_width() };
        let run = (|| -> Result<bool, Failure> {
            if driver.needs_ready {
                let (frame, elapsed) = self.frame(driver, &mut jobs)?;
                driver
                    .check_banner(&frame, self.config.worker_width())
                    .map_err(invalid)?;
                crate::bench::ready(elapsed);
                driver.needs_ready = false;
            }
            let (&id, first) = jobs.first_key_value().unwrap();
            driver.send_id(first.lease.path(), id)?;
            loop {
                while jobs.len() < capacity {
                    let Some(next) = schedule.try_lease() else {
                        break;
                    };
                    let id = driver.next_id;
                    self.begin(driver, &mut jobs, next);
                    driver.send_id(jobs[&id].lease.path(), id)?;
                }
                let (frame, _) = self.frame(driver, &mut jobs)?;
                let (id, mut reply) = driver.route(&frame, &jobs).map_err(invalid)?;
                let job = jobs.remove(&id).unwrap();
                // A normal result can race with cancellation. Honor retirement
                // and keep the timeout regardless of which response won.
                if job.cancelling.is_some() {
                    reply.result = TestResult::Timeout;
                    reply.message = format!("timeout after {}s", self.timeout.as_secs());
                }
                if reply.retire {
                    driver.stop();
                }
                self.finish_job(job, reply.result, reply.message, results);
                if reply.retire {
                    return Ok(false);
                }
                if jobs.is_empty() {
                    return Ok(true);
                }
            }
        })();
        // Killing and reaping the process may take longer than a sibling's
        // remaining budget. Classify timeouts at the instant we failed.
        let failed_at = Instant::now();
        let (status, why) = match run {
            Ok(true) => return true,
            Ok(false) => invalid("worker retired during another request".into()),
            Err(failure) => {
                driver.stop();
                failure
            }
        };
        // A process is the kill boundary. Account for each interrupted
        // sibling once. Replaying an already started test can repeat effects.
        let timeout = status == TestResult::Timeout;
        for (_, job) in jobs {
            let (result, message) = if job.cancelling.is_some() {
                (
                    TestResult::Timeout,
                    format!("timeout after {}s", self.timeout.as_secs()),
                )
            } else if timeout && failed_at.duration_since(job.start) < self.timeout {
                invalid("worker stopped after another request timed out".into())
            } else {
                (status.clone(), why.clone())
            };
            self.finish_job(job, result, message, results);
        }
        false
    }

    fn frame(&self, driver: &Driver, jobs: &mut Jobs) -> Result<(Vec<u8>, Duration), Failure> {
        let mut data = Vec::new();
        let max = match driver.bazel {
            Some(BazelFormat::Json) => 2 * MAX_RECORD + 1024,
            Some(BazelFormat::Proto) => MAX_RECORD + 1024,
            None if driver.needs_ready => 32,
            None => MAX_RECORD,
        };
        loop {
            let mut wait = self.timeout;
            for (&id, job) in jobs.iter_mut() {
                let elapsed = job.start.elapsed();
                if elapsed >= self.timeout && !driver.needs_ready && self.config.worker_cancellation
                {
                    if job.cancelling.is_none() {
                        job.cancelling = Some(Instant::now());
                        driver.cancel(id)?;
                    }
                    let remaining = Duration::from_millis(500)
                        .saturating_sub(job.cancelling.unwrap().elapsed());
                    if !remaining.is_zero() {
                        wait = wait.min(remaining);
                        continue;
                    }
                }
                if elapsed >= self.timeout {
                    return Err((
                        TestResult::Timeout,
                        format!("timeout after {}s", self.timeout.as_secs()),
                    ));
                }
                if !job.warned && elapsed >= crate::pool::SLOW_AFTER {
                    (self.slow)(job.lease.path(), elapsed.as_secs());
                    job.warned = true;
                }
                wait = wait.min(self.timeout - elapsed);
                if !job.warned {
                    wait = wait.min(crate::pool::SLOW_AFTER - elapsed);
                }
            }
            match driver.output.recv_timeout(wait) {
                Ok(Ok((chunk, elapsed))) => {
                    if data.len() + chunk.bytes.len() > max {
                        return Err(invalid("oversized multiplex response".into()));
                    }
                    data.extend(chunk.bytes);
                    if chunk.end_of_line {
                        return Ok((data, elapsed));
                    }
                }
                Ok(Err(e)) => return Err(invalid(format!("invalid worker frame: {e}"))),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(invalid(driver.child.memory_failure().unwrap_or_else(
                        || "worker exited with outstanding requests".into(),
                    )));
                }
            }
        }
    }
}

fn invalid(message: String) -> Failure {
    (TestResult::Error, message)
}

impl Driver {
    fn cancel(&self, id: i32) -> Result<(), Failure> {
        let request = if self.bazel == Some(BazelFormat::Proto) {
            let mut body = Vec::new();
            proto::int32(&mut body, 3, id);
            proto::int32(&mut body, 4, 1);
            proto::frame(&body)
        } else {
            format!("{{\"requestId\":{id},\"cancel\":true}}\n").into_bytes()
        };
        self.enqueue(request)
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn check_banner(&self, frame: &[u8], width: usize) -> Result<(), String> {
        if let Some(format) = self.bazel {
            let reply = decode_response(format, frame)?;
            let id = i32::from(width > 1);
            if reply.request_id == id
                && reply.exit_code == 0
                && (reply.output == "READY" || reply.output == format!("READY {width}"))
            {
                return Ok(());
            }
            return Err(format!(
                "expected READY or READY {width} for Bazel probe requestId {id}"
            ));
        }
        if frame != format!("READY {width}\n").as_bytes()
            && frame != format!("READY {width}\r\n").as_bytes()
        {
            return Err(format!("expected READY {width} from multiplex worker"));
        }
        Ok(())
    }

    fn route(&self, frame: &[u8], jobs: &Jobs) -> Result<(i32, Reply), String> {
        let path = |id| {
            jobs.get(&id)
                .map(|j| j.lease.path())
                .ok_or_else(|| format!("unknown or duplicate worker requestId {id}"))
        };
        let cancelled = |id| {
            path(id)?;
            if jobs[&id].cancelling.is_none() {
                return Err(format!("unexpected cancellation for requestId {id}"));
            }
            Ok((
                id,
                Reply {
                    result: TestResult::Timeout,
                    message: String::new(),
                    retire: false,
                },
            ))
        };
        if let Some(format) = self.bazel {
            let response = parse_response(format, frame)?;
            let id = response.request_id;
            if response.was_cancelled {
                return cancelled(id);
            }
            Ok((id, response.verdict(path(id)?)?))
        } else {
            let row: serde_json::Value =
                serde_json::from_slice(frame).map_err(|e| e.to_string())?;
            let id = row["requestId"]
                .as_i64()
                .and_then(|id| i32::try_from(id).ok())
                .ok_or("missing or invalid READY requestId")?;
            if row["wasCancelled"] == true {
                return cancelled(id);
            }
            Ok((id, decode_row(path(id)?, frame, &row)?))
        }
    }
}
