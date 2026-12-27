//! Exact percentile and timer calibration helpers for latency reports.

use std::hint::black_box;
use std::time::Instant;

/// Summary statistics over a set of nanosecond latency samples.
#[derive(Copy, Clone, Debug, Default)]
pub struct LatencySummary {
    pub count: usize,
    pub mean_ns: f64,
    pub p50_ns: u64,
    pub p95_ns: u64,
    pub p99_ns: u64,
    pub p999_ns: u64,
    pub max_ns: u64,
}

fn percentile_sorted(sorted: &[u64], p: f64) -> u64 {
    let n = sorted.len();
    let idx = ((p * (n - 1) as f64).round() as usize).min(n - 1);
    sorted[idx]
}

/// Sorts `samples` in place and computes mean and nearest-rank percentiles.
pub fn summarize_ns(samples: &mut [u64]) -> LatencySummary {
    assert!(!samples.is_empty(), "samples must not be empty");
    samples.sort_unstable();
    let sum: u128 = samples.iter().map(|&v| v as u128).sum();
    let count = samples.len();
    LatencySummary {
        count,
        mean_ns: sum as f64 / count as f64,
        p50_ns: percentile_sorted(samples, 0.50),
        p95_ns: percentile_sorted(samples, 0.95),
        p99_ns: percentile_sorted(samples, 0.99),
        p999_ns: percentile_sorted(samples, 0.999),
        max_ns: samples[count - 1],
    }
}

/// Measures the median overhead of a single `Instant::now().elapsed()` call in nanoseconds.
pub fn calibrate_instant_overhead_ns(iters: usize) -> u64 {
    let mut samples = Vec::with_capacity(iters.max(1));
    for _ in 0..iters.max(1) {
        let start = Instant::now();
        black_box(start);
        let elapsed = start.elapsed().as_nanos() as u64;
        samples.push(elapsed);
    }
    summarize_ns(&mut samples).p50_ns
}
