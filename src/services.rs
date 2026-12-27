//! Project-owned commands and services shared by every worker in one run.
use crate::{project::Project, safety, schedule::Schedule};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
mod actions;
pub(crate) mod cache;
mod graph;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread;
use std::time::{Duration, Instant};
use wait_timeout::ChildExt;

const POLL: Duration = Duration::from_millis(50);

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Service {
    pub name: String,
    pub command: Vec<String>,
    pub ready: Ready,
    #[serde(default = "default_timeout")]
    pub timeout: u64,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum Ready {
    Stdout {
        stdout: String,
    },
    Tcp {
        tcp: SocketAddr,
    },
    Http {
        http: String,
        #[serde(default = "ok_status")]
        status: u16,
    },
}

fn default_timeout() -> u64 {
    30
}
fn ok_status() -> u16 {
    200
}

fn http_target(url: &str) -> Result<(SocketAddr, &str, &str)> {
    let rest = url
        .strip_prefix("http://")
        .context("expected http://IP:PORT/path")?;
    ensure!(
        !rest.bytes().any(|b| b.is_ascii_control() || b == b' '),
        "invalid HTTP readiness URL"
    );
    let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let address = host
        .parse()
        .context("HTTP readiness requires an IP address and port")?;
    Ok((address, host, if path.is_empty() { "/" } else { path }))
}

pub fn validate(config: &Project) -> Result<()> {
    let mut names = std::collections::HashSet::new();
    for cmd in config.setup.iter().chain(&config.teardown) {
        ensure!(
            cmd.first().is_some_and(|s| !s.is_empty()),
            "setup and teardown require command arrays"
        );
    }
    let rule_services: Vec<_> = config
        .rules
        .iter()
        .filter_map(|(name, rule)| rule.service(name))
        .collect();
    for service in config.services.iter().chain(&rule_services) {
        let name = &service.name;
        ensure!(
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                && names.insert(name),
            "invalid or duplicate service name: {name:?}"
        );
        ensure!(
            service.command.first().is_some_and(|s| !s.is_empty()) && service.timeout > 0,
            "service {name} needs a program and positive timeout"
        );
        match &service.ready {
            Ready::Http { http, status } => {
                http_target(http)?;
                ensure!((100..600).contains(status), "invalid readiness status");
            }
            Ready::Stdout { stdout } => ensure!(
                !stdout.is_empty() && stdout.len() <= 8192 && !stdout.contains(['\n', '\r']),
                "expected a single stdout readiness line"
            ),
            Ready::Tcp { .. } => {}
        }
    }
    Ok(())
}

fn command(config: &Project, argv: &[String]) -> Command {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]).envs(&config.env).stdin(Stdio::null());
    cmd
}

fn hook(config: &Project, argv: &[String], timeout: Duration, stop: &AtomicBool) -> Result<()> {
    let mut child = safety::spawn(command(config, argv).stdout(Stdio::from(std::io::stderr())))?;
    let start = Instant::now();
    let status = loop {
        ensure!(!stop.load(Ordering::Acquire), "cancelled");
        let left = timeout.saturating_sub(start.elapsed());
        ensure!(!left.is_zero(), "hook timed out");
        if let Some(status) = child.wait_timeout(left.min(POLL))? {
            break status;
        }
    };
    ensure!(status.success(), "hook exited with {status}");
    Ok(())
}

// Only the first HTTP response line is needed. Bound both bytes and wall time,
// including peers that dribble bytes or never terminate the line.
fn probe_http(url: &str, expected: u16, budget: Duration) -> Result<bool> {
    let (addr, host, path) = http_target(url)?;
    let start = Instant::now();
    let remaining = || budget.saturating_sub(start.elapsed());
    let mut stream = TcpStream::connect_timeout(&addr, budget)?;
    stream.set_write_timeout(Some(remaining()))?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
    )?;
    let mut bytes = [0; 4096];
    let mut len = 0;
    while len < bytes.len() && !remaining().is_zero() {
        stream.set_read_timeout(Some(remaining()))?;
        let n = stream.read(&mut bytes[len..])?;
        if n == 0 {
            break;
        }
        len += n;
        if let Some(end) = bytes[..len].iter().position(|&b| b == b'\n') {
            let mut line = std::str::from_utf8(&bytes[..end])?.split_ascii_whitespace();
            return Ok(matches!(line.next(), Some("HTTP/1.0" | "HTTP/1.1"))
                && line.next().and_then(|s| s.parse().ok()) == Some(expected));
        }
    }
    Ok(false)
}

struct Running {
    child: safety::Child,
    log: PathBuf,
    name: String,
}

impl Running {
    fn check(&mut self) -> Result<()> {
        if let Some(status) = self.child.try_wait()? {
            bail!(
                "service {} exited unexpectedly ({status}), see {}",
                self.name,
                self.log.display()
            );
        }
        Ok(())
    }
}

fn launch(config: &Project, spec: &Service, dir: &Path, stop: &AtomicBool) -> Result<Running> {
    let start = Instant::now();
    let deadline = Duration::from_secs(spec.timeout);
    let name = &spec.name;
    let log = dir.join(format!("service-{name}-{}.log", std::process::id()));
    let mut file = File::create(&log)?;
    eprintln!("[testrunner] starting {name}, log {}", log.display());
    let mut cmd = command(config, &spec.command);
    cmd.stderr(file.try_clone()?);
    // A pipe is needed only to distinguish an exact stdout line from stderr.
    let (tx, rx) = mpsc::channel();
    if matches!(spec.ready, Ready::Stdout { .. }) {
        cmd.stdout(Stdio::piped());
    } else {
        cmd.stdout(file.try_clone()?);
    }
    let mut child = safety::spawn(&mut cmd)?;
    if let Ready::Stdout { stdout } = &spec.ready {
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let expected = stdout.clone();
        thread::Builder::new().spawn(move || -> std::io::Result<()> {
            let mut line = Vec::new();
            let mut notified = false;
            while let Some(event) = crate::output::read_event(&mut reader)? {
                file.write_all(&event.bytes)?;
                if notified {
                    continue;
                }
                if line.len() <= expected.len() + 1 {
                    line.extend(event.bytes);
                }
                if event.end_of_line {
                    if line
                        .strip_suffix(b"\r\n")
                        .or_else(|| line.strip_suffix(b"\n"))
                        == Some(expected.as_bytes())
                    {
                        let _ = tx.send(());
                        notified = true;
                    }
                    line.clear();
                }
            }
            Ok(())
        })?;
    }
    let mut running = Running {
        child,
        name: name.clone(),
        log,
    };
    loop {
        ensure!(!stop.load(Ordering::Acquire), "cancelled");
        running.check()?;
        let budget = deadline
            .saturating_sub(start.elapsed())
            .min(Duration::from_millis(400));
        ensure!(
            !budget.is_zero(),
            "service {name} readiness timed out after {}s, see {}",
            spec.timeout,
            running.log.display()
        );
        let ready = match &spec.ready {
            Ready::Tcp { tcp } => TcpStream::connect_timeout(tcp, budget).is_ok(),
            Ready::Http { http, status } => probe_http(http, *status, budget).unwrap_or(false),
            Ready::Stdout { .. } => rx.try_recv().is_ok(),
        };
        if ready {
            running.check()?;
            eprintln!(
                "[testrunner] {name} ready in {:.2}s",
                start.elapsed().as_secs_f64()
            );
            return Ok(running);
        }
        thread::sleep(POLL.min(deadline.saturating_sub(start.elapsed())));
    }
}

#[derive(Default)]
pub struct Services(Vec<Running>);

impl Services {
    pub fn check(&mut self) -> Result<()> {
        self.0.iter_mut().try_for_each(Running::check)
    }

    pub fn supervise<T>(
        &mut self,
        schedule: Option<&Schedule>,
        run: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        if self.0.is_empty() {
            return run();
        }
        self.check()?;
        thread::scope(|scope| {
            let (stop, rx) = mpsc::channel::<()>();
            let monitor = scope.spawn(move || {
                while matches!(rx.recv_timeout(POLL), Err(mpsc::RecvTimeoutError::Timeout)) {
                    if let Err(error) = self.check() {
                        if let Some(schedule) = schedule {
                            schedule.cancel();
                        }
                        safety::kill_children();
                        return Err(error);
                    }
                }
                self.check()
            });
            let result = run();
            drop(stop);
            monitor.join().expect("service monitor panicked")?;
            result
        })
    }
}

pub fn with_services<T>(
    config: &Project,
    results: &Path,
    list: bool,
    rules: &[&str],
    run: impl FnOnce(&mut Services) -> Result<T>,
) -> Result<T> {
    let mut services = Services::default();
    if list
        || (rules.is_empty()
            && config.setup.is_empty()
            && config.services.is_empty()
            && config.teardown.is_empty())
    {
        return run(&mut services);
    }
    let stop = AtomicBool::new(false);
    let timeout = Duration::from_secs(config.timeout.unwrap_or(60));
    let result = (|| {
        for argv in &config.setup {
            hook(config, argv, timeout, &stop)
                .with_context(|| format!("setup failed: {}", argv[0]))?;
        }
        graph::run(config, results, rules, &mut services)?;
        if !config.services.is_empty() {
            fs::create_dir_all(results)?;
        }
        for spec in &config.services {
            services.check()?;
            services.0.push(
                launch(config, spec, results, &stop)
                    .with_context(|| format!("starting service {}", spec.name))?,
            );
        }
        run(&mut services)
    })();
    while let Some(mut service) = services.0.pop() {
        // Let the supervisor shut down its own descendants first. Child::drop
        // still kills the entire group if the leader stalls or leaves helpers.
        #[cfg(unix)]
        if matches!(service.child.try_wait(), Ok(None)) {
            unsafe {
                libc::kill(service.child.id() as i32, libc::SIGTERM);
            }
            let _ = service.child.wait_timeout(Duration::from_secs(2));
        }
    }
    let mut result = result;
    for argv in &config.teardown {
        if let Err(error) = hook(config, argv, timeout, &stop)
            .with_context(|| format!("teardown failed: {}", argv[0]))
        {
            if result.is_ok() {
                result = Err(error);
            } else {
                eprintln!("{error:#}");
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn readiness_requires_one_unambiguous_check() {
        for invalid in [
            json!({"stdout":"READY","tcp":"127.0.0.1:1234"}),
            json!({"http":"http://127.0.0.1:1234/","typo":200}),
            json!({}),
        ] {
            assert!(serde_json::from_value::<Ready>(invalid).is_err());
        }
        let ready = serde_json::from_value::<Ready>(json!({"http":"http://[::1]:80"})).unwrap();
        assert!(matches!(ready, Ready::Http { status: 200, .. }));
        assert_eq!(http_target("http://[::1]:80").unwrap().2, "/");
        assert!(http_target("http://127.0.0.1:80/\r\nInjected").is_err());
        assert!(http_target("https://127.0.0.1:443/").is_err());
    }

    #[test]
    #[ignore = "requires loopback sockets"]
    fn http_readiness_checks_path_and_status() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/ready", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            use std::io::BufRead;
            for status in [503, 204] {
                let (mut socket, _) = listener.accept().unwrap();
                let mut input = BufReader::new(&socket);
                let mut request = String::new();
                input.read_line(&mut request).unwrap();
                assert_eq!(request, "GET /ready HTTP/1.1\r\n");
                write!(socket, "HTTP/1.1 {status} status\r\n\r\n").unwrap();
            }
        });
        for ready in [false, true] {
            assert_eq!(
                probe_http(&url, 204, Duration::from_secs(1)).unwrap(),
                ready
            );
        }
        server.join().unwrap();
    }
}
