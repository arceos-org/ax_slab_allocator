//! Criterion macro-workload benchmarks modeling kernel allocation patterns.

mod common;

use std::time::Duration;

use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};

use common::trace::{generate_trace, replay_trace, Trace, WorkloadProfile};
use common::{AxSlab, BenchAllocator, BenchHeap, Buddy, MIB};

fn run_trace_bench<A: BenchAllocator>(
    group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
    case_name: &str,
    heap: &mut BenchHeap<A>,
    trace: &Trace,
    slots: &mut [usize],
    touch: bool,
) {
    // Warm up once so steady-state throughput reflects warmed slabs/cache.
    replay_trace(heap, trace, slots, touch);

    group.throughput(Throughput::Elements(trace.ops.len() as u64));
    group.bench_function(BenchmarkId::new(A::NAME, case_name), |b| {
        b.iter(|| replay_trace(heap, trace, slots, touch));
    });
}

fn bench_kernel_steady_churn(c: &mut Criterion) {
    let trace = generate_trace(
        "kernel_steady_churn",
        WorkloadProfile::KernelSteady {
            target_live: 1024,
            steps: 20_000,
        },
        0xA51A_B001,
    );
    let mut slots = vec![0usize; trace.num_slots];

    let mut group = c.benchmark_group("kernel_steady_churn");
    group.sample_size(30);
    group.measurement_time(Duration::from_secs(3));

    for (label, touch) in [("no_touch", false), ("with_touch", true)] {
        let mut ax_heap = BenchHeap::<AxSlab>::new(32 * MIB);
        run_trace_bench(&mut group, label, &mut ax_heap, &trace, &mut slots, touch);

        let mut buddy_heap = BenchHeap::<Buddy>::new(32 * MIB);
        run_trace_bench(
            &mut group,
            label,
            &mut buddy_heap,
            &trace,
            &mut slots,
            touch,
        );
    }

    group.finish();
}

fn bench_burst_wavefront(c: &mut Criterion) {
    let trace = generate_trace(
        "burst_wavefront",
        WorkloadProfile::BurstWavefront {
            waves: 16,
            wave_size: 512,
        },
        0xA51A_B002,
    );
    let mut slots = vec![0usize; trace.num_slots];

    let mut group = c.benchmark_group("burst_wavefront");
    group.sample_size(30);
    group.measurement_time(Duration::from_secs(3));

    let mut ax_heap = BenchHeap::<AxSlab>::new(32 * MIB);
    run_trace_bench(
        &mut group,
        "with_touch",
        &mut ax_heap,
        &trace,
        &mut slots,
        true,
    );

    let mut buddy_heap = BenchHeap::<Buddy>::new(32 * MIB);
    run_trace_bench(
        &mut group,
        "with_touch",
        &mut buddy_heap,
        &trace,
        &mut slots,
        true,
    );

    group.finish();
}

fn bench_small_only_churn(c: &mut Criterion) {
    let trace = generate_trace(
        "small_only_churn",
        WorkloadProfile::SmallOnlyChurn {
            target_live: 2048,
            steps: 20_000,
        },
        0xA51A_B003,
    );
    let mut slots = vec![0usize; trace.num_slots];

    let mut group = c.benchmark_group("small_only_churn");
    group.sample_size(30);
    group.measurement_time(Duration::from_secs(3));

    let mut ax_heap = BenchHeap::<AxSlab>::new(16 * MIB);
    run_trace_bench(
        &mut group,
        "no_touch",
        &mut ax_heap,
        &trace,
        &mut slots,
        false,
    );

    let mut buddy_heap = BenchHeap::<Buddy>::new(16 * MIB);
    run_trace_bench(
        &mut group,
        "no_touch",
        &mut buddy_heap,
        &trace,
        &mut slots,
        false,
    );

    group.finish();
}

fn bench_over_aligned_mix(c: &mut Criterion) {
    let trace = generate_trace(
        "over_aligned_mix",
        WorkloadProfile::OverAlignedMix {
            target_live: 256,
            steps: 8_000,
        },
        0xA51A_B004,
    );
    let mut slots = vec![0usize; trace.num_slots];

    let mut group = c.benchmark_group("over_aligned_mix");
    group.sample_size(30);
    group.measurement_time(Duration::from_secs(3));

    let mut ax_heap = BenchHeap::<AxSlab>::new(32 * MIB);
    run_trace_bench(
        &mut group,
        "no_touch",
        &mut ax_heap,
        &trace,
        &mut slots,
        false,
    );

    let mut buddy_heap = BenchHeap::<Buddy>::new(32 * MIB);
    run_trace_bench(
        &mut group,
        "no_touch",
        &mut buddy_heap,
        &trace,
        &mut slots,
        false,
    );

    group.finish();
}

fn make_multi_region_heap<A: BenchAllocator>() -> BenchHeap<A> {
    let mut heap = BenchHeap::<A>::new(4 * MIB);
    for _ in 0..3 {
        heap.add_region(4 * MIB);
    }
    heap
}

fn bench_add_memory_multi_region(c: &mut Criterion) {
    let trace = generate_trace(
        "add_memory_multi_region",
        WorkloadProfile::KernelSteady {
            target_live: 1024,
            steps: 10_000,
        },
        0xA51A_B005,
    );
    let mut slots = vec![0usize; trace.num_slots];

    let mut group = c.benchmark_group("add_memory_multi_region");
    group.sample_size(30);
    group.measurement_time(Duration::from_secs(3));

    let mut ax_heap = make_multi_region_heap::<AxSlab>();
    run_trace_bench(
        &mut group,
        "4x4MiB",
        &mut ax_heap,
        &trace,
        &mut slots,
        false,
    );

    let mut buddy_heap = make_multi_region_heap::<Buddy>();
    run_trace_bench(
        &mut group,
        "4x4MiB",
        &mut buddy_heap,
        &trace,
        &mut slots,
        false,
    );

    group.finish();
}

criterion_group!(
    benches,
    bench_kernel_steady_churn,
    bench_burst_wavefront,
    bench_small_only_churn,
    bench_over_aligned_mix,
    bench_add_memory_multi_region,
);
criterion_main!(benches);
