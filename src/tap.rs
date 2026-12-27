//! File-level TAP consumer and streaming producer. Treat a nested suite as
//! one test point, using its unindented summary as the authoritative outcome.
use crate::model::{TestExecution, TestResult};
use std::{
    fs,
    io::{self, BufReader, Read, Write},
    path::Path,
};

#[derive(Default)]
struct Parser {
    plan: Option<usize>,
    trailing_plan: bool,
    version: bool,
    count: usize,
    ignored: usize,
    failure: Option<String>,
    invalid: Option<String>,
}

impl Parser {
    fn line(&mut self, line: &str) -> Result<(), String> {
        let text = line.trim_end();
        if text.trim_start().starts_with("Bail out!") {
            return Err(text.trim().into());
        }
        if text.is_empty() || text.starts_with(['#', ' ', '\t']) {
            return Ok(());
        }
        if let Some(v) = text.strip_prefix("TAP version ") {
            if !matches!(v, "13" | "14") || self.count != 0 || self.plan.is_some() || self.version {
                return Err("invalid TAP version or misplaced version line".into());
            }
            self.version = true;
            return Ok(());
        }
        if let Some(rest) = text.strip_prefix("1..") {
            if self.plan.is_some() {
                return Err("duplicate TAP plan".into());
            }
            let n = rest.split_once('#').map_or(rest, |p| p.0).trim();
            self.plan = Some(n.parse().map_err(|_| "invalid TAP plan")?);
            self.trailing_plan = self.count > 0;
            return Ok(());
        }
        let (passed, rest) = if let Some(rest) = text.strip_prefix("not ok") {
            (false, rest)
        } else if let Some(rest) = text.strip_prefix("ok") {
            (true, rest)
        } else {
            return Err(format!("unexpected TAP line: {text}"));
        };
        if self.trailing_plan || (!rest.is_empty() && !rest.starts_with(char::is_whitespace)) {
            return Err("invalid or misplaced TAP test point".into());
        }
        self.count += 1;
        if let Some(id) = rest.split_whitespace().next() {
            if id.bytes().all(|b| b.is_ascii_digit()) && id.parse::<usize>() != Ok(self.count) {
                return Err(format!("expected TAP point {}, received {id}", self.count));
            }
        }
        let directive = rest.rsplit_once('#').and_then(|(prefix, suffix)| {
            if !prefix.ends_with(char::is_whitespace) {
                return None;
            }
            suffix.split_whitespace().next()
        });
        if directive.is_some_and(|word| {
            word.eq_ignore_ascii_case("SKIP") || word.eq_ignore_ascii_case("TODO")
        }) {
            self.ignored += 1;
        } else if !passed && self.failure.is_none() {
            self.failure = Some(text.to_string());
        }
        Ok(())
    }

    fn finish(self) -> (TestResult, String) {
        if let Some(reason) = self.invalid {
            return (TestResult::Error, reason);
        }
        if self.plan != Some(self.count) {
            return (
                TestResult::Error,
                format!(
                    "missing or mismatched TAP plan ({} points, plan {:?})",
                    self.count, self.plan
                ),
            );
        }
        if let Some(failure) = self.failure {
            return (TestResult::Fail, failure);
        }
        if self.count == self.ignored {
            return (TestResult::Skip, String::new());
        }
        (TestResult::Pass, String::new())
    }
}

pub fn read(input: impl Read) -> (TestResult, String) {
    let mut reader = BufReader::new(input);
    let mut parser = Parser::default();
    let mut line = Vec::new();
    // Keep draining even after a malformed line, so a guest cannot block
    // waiting for space on its stdout pipe. Retain at most one bounded line.
    loop {
        let chunk = match crate::output::read_event(&mut reader) {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(error) => return (TestResult::Error, error.to_string()),
        };
        if parser.invalid.is_some() {
            continue;
        }
        if line.len() + chunk.bytes.len() > crate::output::MAX_RETAINED_OUTPUT {
            parser.invalid = Some("TAP line exceeds 64 KiB".into());
            continue;
        }
        line.extend_from_slice(&chunk.bytes);
        if chunk.end_of_line {
            parser.invalid = parser.line(&String::from_utf8_lossy(&line)).err();
            line.clear();
        }
    }
    if !line.is_empty() && parser.invalid.is_none() {
        parser.invalid = parser.line(&String::from_utf8_lossy(&line)).err();
    }
    parser.finish()
}

pub struct Writer {
    stream: Box<dyn Write + Send>,
    next: usize,
}

impl Writer {
    pub fn open(caller: &Path, destination: &str, total: usize) -> io::Result<Self> {
        let mut stream: Box<dyn Write + Send> = if destination == "-" {
            Box::new(io::stdout())
        } else {
            let path = caller.join(destination);
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)?;
            }
            Box::new(fs::File::create(path)?)
        };
        writeln!(stream, "TAP version 13")?;
        if total == 0 {
            writeln!(stream, "1..0 # SKIP no selected cases")?;
        } else {
            writeln!(stream, "1..{total}")?;
        }
        stream.flush()?;
        Ok(Self { stream, next: 1 })
    }
    pub fn case(&mut self, case: &TestExecution) -> io::Result<()> {
        let name = case
            .path
            .to_string_lossy()
            .replace(['\n', '\r', '\t'], " ")
            .replace('#', "\\#");
        let (status, tag) = match case.result {
            TestResult::Pass => ("ok", ""),
            TestResult::Skip => ("ok", " # SKIP"),
            TestResult::Fail => ("not ok", ""),
            TestResult::Timeout => ("not ok", " (timeout)"),
            TestResult::Error => ("not ok", " (error)"),
        };
        writeln!(self.stream, "{status} {} - {name}{tag}", self.next)?;
        if status == "not ok" {
            for line in case.message.lines() {
                writeln!(self.stream, "# {}", line.replace('\r', " "))?;
            }
        }
        self.next += 1;
        self.stream.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parent_verdict_governs_subtests_and_directives() {
        for (sample, expected) in [
            (
                "TAP version 13\n    ok 1 - child\n    1..1\nok 1 - parent\nnot ok 2 # TODO\n1..2\n",
                TestResult::Pass,
            ),
            ("1..2\nok 1 # skip\nnot ok 2 # TODO later", TestResult::Skip),
            ("TAP version 14\n1..0 # SKIP", TestResult::Skip),
            ("ok 1\nnot ok 2\n1..2", TestResult::Fail),
            ("1..1\nok 1\nBail out! broken", TestResult::Error),
            ("1..1\nok 2", TestResult::Error),
            ("ok 1", TestResult::Error),
            ("ok 1\n1..1\nok 2", TestResult::Error),
            ("1..2\nok 1", TestResult::Error),
        ] {
            assert_eq!(read(sample.as_bytes()).0, expected, "{sample}");
        }
    }
    #[test]
    fn failures_beyond_the_diagnostic_limit_are_counted() {
        let text = format!("{}not ok 1\n1..1\n", "# comment\n".repeat(20_000));
        assert_eq!(read(text.as_bytes()).0, TestResult::Fail);
    }
}
