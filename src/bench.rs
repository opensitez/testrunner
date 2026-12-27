//! Each sample uses a fresh schedule and worker pool, sharing only discovery and services.
use crate::model::TestExecution;
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    sync::{
        OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

static ACTIVE: AtomicBool = AtomicBool::new(false);
static PEAK: AtomicU64 = AtomicU64::new(0);
static SPAWNS: AtomicU64 = AtomicU64::new(0);
static SPAWN_US: AtomicU64 = AtomicU64::new(0);
static BOOTS: AtomicU64 = AtomicU64::new(0);
static READY_US: AtomicU64 = AtomicU64::new(0);
pub fn active() -> bool {
    ACTIVE.load(Relaxed)
}
pub fn memory(bytes: u64) {
    PEAK.fetch_max(bytes, Relaxed);
}
pub fn spawned(elapsed: Duration) {
    if active() {
        SPAWNS.fetch_add(1, Relaxed);
        SPAWN_US.fetch_add(elapsed.as_micros() as u64, Relaxed);
    }
}
pub fn ready(elapsed: Duration) {
    if active() {
        BOOTS.fetch_add(1, Relaxed);
        READY_US.fetch_add(elapsed.as_micros() as u64, Relaxed);
    }
}
#[derive(Serialize)]
struct Sample {
    mode: &'static str,
    seconds: f64,
    cases_per_second: f64,
    first_result_ms: f64,
    processes: u64,
    mean_spawn_ms: Option<f64>,
    mean_ready_ms: Option<f64>,
    peak_process_mib: Option<f64>,
    changed: Vec<String>,
    errors: usize,
    timeouts: usize,
}
fn mean(sum: &AtomicU64, count: &AtomicU64) -> Option<f64> {
    let n = count.load(Relaxed);
    (n > 0).then(|| sum.load(Relaxed) as f64 / n as f64 / 1000.)
}
fn display(value: Option<f64>) -> String {
    value.map_or_else(|| "n/a".into(), |n| format!("{n:.2}"))
}
fn median(samples: &[Sample], mode: &str) -> f64 {
    let mut times: Vec<_> = samples
        .iter()
        .filter(|s| s.mode == mode)
        .map(|s| s.seconds)
        .collect();
    times.sort_by(f64::total_cmp);
    (times[(times.len() - 1) / 2] + times[times.len() / 2]) / 2.
}
pub fn run(
    repeat: usize,
    json: bool,
    count: usize,
    runtime: &str,
    jobs: usize,
    worker_concurrency: usize,
    mut execute: impl FnMut(bool, &(dyn Fn(&TestExecution) + Sync)) -> Result<Vec<TestExecution>>,
) -> Result<bool> {
    ensure!(count > 0, "no cases to benchmark");
    let mut samples = Vec::new();
    let mut reference = None;
    let mut consistent = true;
    let mut healthy = true;
    if !json {
        println!(
            "Mode    Seconds    Cases/s    First ms    Spawns   Spawn ms   Ready ms   Peak MiB   Changed"
        );
    }
    for round in 0..repeat {
        for cold in [round % 2 != 0, round % 2 == 0] {
            for metric in [&PEAK, &SPAWNS, &SPAWN_US, &BOOTS, &READY_US] {
                metric.store(0, Relaxed);
            }
            let first = OnceLock::new();
            ACTIVE.store(true, Relaxed);
            let start = Instant::now();
            let executions = execute(cold, &|_| {
                first.get_or_init(|| start.elapsed());
            });
            let seconds = start.elapsed().as_secs_f64().max(f64::EPSILON);
            ACTIVE.store(false, Relaxed);
            let rows = executions?;
            let verdicts: BTreeMap<_, _> = rows.into_iter().map(|e| (e.path, e.result)).collect();
            ensure!(verdicts.len() == count, "incomplete benchmark sample");
            let errors = verdicts
                .values()
                .filter(|&&r| r == crate::model::TestResult::Error)
                .count();
            let timeouts = verdicts
                .values()
                .filter(|&&r| r == crate::model::TestResult::Timeout)
                .count();
            healthy &= errors + timeouts == 0;
            let base = reference.get_or_insert_with(|| verdicts.clone());
            let changed: Vec<_> = base
                .iter()
                .filter(|(k, v)| verdicts.get(*k) != Some(*v))
                .map(|(k, _)| k.display().to_string())
                .collect();
            consistent &= changed.is_empty();
            let peak = PEAK.load(Relaxed);
            let sample = Sample {
                mode: if cold { "cold" } else { "warm" },
                seconds,
                cases_per_second: count as f64 / seconds,
                first_result_ms: first.get().context("missing first verdict")?.as_secs_f64()
                    * 1000.,
                processes: SPAWNS.load(Relaxed),
                mean_spawn_ms: mean(&SPAWN_US, &SPAWNS),
                mean_ready_ms: mean(&READY_US, &BOOTS),
                peak_process_mib: (peak > 0).then(|| peak as f64 / 1048576.),
                changed,
                errors,
                timeouts,
            };
            if !json {
                println!(
                    "{:4} {:10.3} {:10.1} {:11.2} {:9} {:>10} {:>10} {:>10} {:9}",
                    sample.mode,
                    seconds,
                    sample.cases_per_second,
                    sample.first_result_ms,
                    sample.processes,
                    display(sample.mean_spawn_ms),
                    display(sample.mean_ready_ms),
                    display(sample.peak_process_mib),
                    sample.changed.len()
                );
                for name in sample.changed.iter().take(10) {
                    eprintln!("verdict changed: {name}");
                }
            }
            samples.push(sample);
        }
    }
    let speedup =
        (consistent && healthy).then(|| median(&samples, "cold") / median(&samples, "warm"));
    if json {
        println!(
            "{}",
            serde_json::json!({"cases":count,"runtime":runtime,"jobs":jobs,"worker_concurrency":worker_concurrency,
            "samples":samples,"consistent":consistent,"healthy":healthy,"speedup":speedup})
        );
    } else if let Some(speedup) = speedup {
        println!("{count} cases, identical verdicts. Median cold / warm time: {speedup:.2}x");
    } else {
        eprintln!("Verdicts changed or a sample contained errors or timeouts. No valid speedup.");
    }
    Ok(consistent && healthy)
}
